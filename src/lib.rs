use chrono::{SecondsFormat, Utc};
use serde_json::{json, Map, Value};
use std::{collections::HashMap, fs, path::Path, time::Instant};
use sysinfo::{Components, Disks, Networks, System, Users, MINIMUM_CPU_UPDATE_INTERVAL};

mod inventory;
#[cfg(target_os = "linux")]
mod linux_metrics;
#[cfg(target_os = "macos")]
mod macos_metrics;
#[cfg(windows)]
mod windows_metrics;

#[derive(Clone, Debug)]
struct DiskCounter {
    name: String,
    read_bytes: u64,
    write_bytes: u64,
    read_count: Option<u64>,
    write_count: Option<u64>,
}

pub struct Monitor {
    system: System,
    disks: Disks,
    networks: Networks,
    components: Components,
    previous_at: Option<Instant>,
    cpu_sample_at: Instant,
    #[cfg(windows)]
    previous_cpu: Option<Vec<windows_metrics::CpuTimes>>,
    previous_disk: HashMap<String, DiskCounter>,
    previous_network: HashMap<String, (u64, u64)>,
    gpu_inventory: Option<Vec<Value>>,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub processes: bool,
    pub hardware: bool,
    pub gpu: bool,
    pub limit: usize,
    pub environment: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            processes: true,
            hardware: false,
            gpu: false,
            limit: 50,
            environment: None,
        }
    }
}

impl Default for Monitor {
    fn default() -> Self {
        Self::new()
    }
}

impl Monitor {
    pub fn new() -> Self {
        let mut system = System::new_all();
        system.refresh_cpu_all();
        Self {
            system,
            disks: Disks::new_with_refreshed_list(),
            networks: Networks::new_with_refreshed_list(),
            components: Components::new_with_refreshed_list(),
            previous_at: None,
            cpu_sample_at: Instant::now(),
            #[cfg(windows)]
            previous_cpu: windows_metrics::cpu_times(),
            previous_disk: HashMap::new(),
            previous_network: HashMap::new(),
            gpu_inventory: None,
        }
    }

    pub fn snapshot(&mut self, options: &Options) -> Value {
        if self.previous_at.is_none() {
            let remaining =
                MINIMUM_CPU_UPDATE_INTERVAL.saturating_sub(self.cpu_sample_at.elapsed());
            if !remaining.is_zero() {
                std::thread::sleep(remaining);
            }
        }
        let now = Instant::now();
        let elapsed = self
            .previous_at
            .map(|at| now.duration_since(at).as_secs_f64())
            .unwrap_or(0.0);
        self.system.refresh_all();
        self.cpu_sample_at = Instant::now();
        self.disks.refresh(true);
        self.networks.refresh(true);
        if options.hardware {
            self.components.refresh(true);
        }

        let total_memory = self.system.total_memory();
        let used_memory = self.system.used_memory();
        let total_swap = self.system.total_swap();
        let used_swap = self.system.used_swap();
        let cpus = self.system.cpus();
        let mut cpu_percent = round(self.system.global_cpu_usage() as f64, 1);
        let mut per_core_percent = cpus
            .iter()
            .map(|cpu| round(cpu.cpu_usage() as f64, 1))
            .collect::<Vec<_>>();
        #[cfg(windows)]
        if let Some(current) = windows_metrics::cpu_times() {
            if let Some(previous) = &self.previous_cpu {
                if let Some((global, per_core)) = windows_metrics::cpu_usage(previous, &current) {
                    cpu_percent = global;
                    per_core_percent = per_core;
                }
            }
            self.previous_cpu = Some(current);
        }
        let cpu = json!({
            "percent": cpu_percent,
            "per_core_percent": per_core_percent,
            "logical_count": cpus.len(),
            "physical_count": System::physical_core_count(),
            "frequency_mhz": cpus.first().map(|cpu| cpu.frequency()),
        });
        #[cfg(unix)]
        let cpu = {
            let mut cpu = cpu;
            let load = System::load_average();
            cpu["load_average"] = json!([load.one, load.five, load.fifteen]);
            cpu
        };

        let disks: Vec<_> = self
            .disks
            .iter()
            .map(|disk| {
                let total = disk.total_space();
                let free = disk.available_space();
                #[cfg(windows)]
                let device = disk.mount_point().to_string_lossy();
                #[cfg(not(windows))]
                let device = disk.name().to_string_lossy();
                json!({
                    "device": if device.is_empty() { disk.mount_point().to_string_lossy() } else { device },
                    "mount": disk.mount_point().to_string_lossy(),
                    "filesystem": disk.file_system().to_string_lossy(),
                    "total_bytes": total,
                    "used_bytes": total.saturating_sub(free),
                    "free_bytes": free,
                    "percent": percent(total.saturating_sub(free), total),
                })
            })
            .collect();
        let mut next_disk = HashMap::new();
        let disk_io: Vec<_> = disk_counters(&self.disks)
            .into_iter()
            .map(|current| {
                let mut row = json!({
                    "name": current.name,
                    "read_bytes": current.read_bytes,
                    "write_bytes": current.write_bytes,
                });
                if let Some(count) = current.read_count {
                    row["read_count"] = json!(count);
                }
                if let Some(count) = current.write_count {
                    row["write_count"] = json!(count);
                }
                if let Some(previous) = self.previous_disk.get(&current.name) {
                    if elapsed > 0.0 {
                        row["read_bytes_per_second"] =
                            json!(rate(current.read_bytes, previous.read_bytes, elapsed));
                        row["write_bytes_per_second"] =
                            json!(rate(current.write_bytes, previous.write_bytes, elapsed));
                        if let (Some(a), Some(b)) = (current.read_count, previous.read_count) {
                            row["read_count_per_second"] = json!(rate(a, b, elapsed));
                        }
                        if let (Some(a), Some(b)) = (current.write_count, previous.write_count) {
                            row["write_count_per_second"] = json!(rate(a, b, elapsed));
                        }
                    }
                }
                next_disk.insert(current.name.clone(), current);
                row
            })
            .collect();
        let mut next_network = HashMap::new();
        let network: Vec<_> = self
            .networks
            .iter()
            .map(|(name, data)| {
                let current = (data.total_transmitted(), data.total_received());
                let mut row = json!({
                    "name": name,
                    "bytes_sent": current.0,
                    "bytes_recv": current.1,
                    "packets_sent": data.total_packets_transmitted(),
                    "packets_recv": data.total_packets_received(),
                });
                if let Some(previous) = self.previous_network.get(name) {
                    if elapsed > 0.0 {
                        row["bytes_sent_per_second"] = json!(rate(current.0, previous.0, elapsed));
                        row["bytes_recv_per_second"] = json!(rate(current.1, previous.1, elapsed));
                    }
                }
                next_network.insert(name.clone(), current);
                row
            })
            .collect();
        self.previous_at = Some(now);
        self.previous_disk = next_disk;
        self.previous_network = next_network;

        let mut environment = detect_environment();
        if let Some(hint) = &options.environment {
            environment["hint"] = json!(hint);
        }
        let boot = System::boot_time();
        let boot_time = chrono::DateTime::from_timestamp(boot as i64, 0)
            .map(|dt| dt.to_rfc3339_opts(SecondsFormat::Secs, true));
        let mut result = json!({
            "version": 1,
            "timestamp": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            "host": {
                "name": System::host_name(),
                "platform": System::long_os_version(),
                "machine": std::env::consts::ARCH,
                "python": null,
                "boot_time": boot_time,
                "uptime_seconds": System::uptime(),
            },
            "environment": environment,
            "cpu": cpu,
            "memory": {
                "total_bytes": total_memory,
                "available_bytes": self.system.available_memory(),
                "used_bytes": used_memory,
                "percent": percent(used_memory, total_memory),
            },
            "swap": {
                "total_bytes": total_swap,
                "used_bytes": used_swap,
                "percent": percent(used_swap, total_swap),
            },
            "disks": disks,
            "disk_io": disk_io,
            "network": network,
            "cgroup": cgroup(),
        });
        if options.processes {
            let users = Users::new_with_refreshed_list();
            let mut rows: Vec<_> = self
                .system
                .processes()
                .iter()
                .map(|(pid, process)| {
                    let user = process
                        .user_id()
                        .and_then(|id| users.iter().find(|user| user.id() == id))
                        .map(|user| user.name());
                    json!({
                        "pid": pid.as_u32(),
                        "name": process.name().to_string_lossy(),
                        "user": user,
                        "status": process_status(process.status()),
                        "cpu_percent": round(process.cpu_usage() as f64, 1),
                        "memory_bytes": process.memory(),
                    })
                })
                .collect();
            let count = rows.len();
            rows.sort_by(|a, b| {
                b["memory_bytes"]
                    .as_u64()
                    .cmp(&a["memory_bytes"].as_u64())
                    .then_with(|| {
                        b["cpu_percent"]
                            .as_f64()
                            .partial_cmp(&a["cpu_percent"].as_f64())
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
            });
            rows.truncate(options.limit.min(500));
            result["processes"] = json!(rows);
            result["process_count"] = json!(count);
        }
        if options.hardware {
            let mut sensors = json!({});
            let temperatures: Vec<_> = self.components.iter().filter(|component| valid_temperature(component.temperature())).map(|component| {
                json!({"label": component.label(), "current": component.temperature(), "high": null, "critical": component.critical()})
            }).collect();
            if !temperatures.is_empty() {
                sensors["sensors_temperatures"] = json!({"sysinfo": temperatures});
            }
            #[cfg(target_os = "linux")]
            linux_metrics::add_sensors(&mut sensors);
            #[cfg(target_os = "macos")]
            macos_metrics::add_sensors(&mut sensors);
            #[cfg(windows)]
            if let Some(battery) = windows_metrics::battery() {
                sensors["sensors_battery"] = battery;
            }
            result["sensors"] = sensors;
            if let Some(first) = cpus.first() {
                result["hardware"] = json!({"brand_raw": first.brand(), "arch": std::env::consts::ARCH, "bits": usize::BITS, "hz_advertised_friendly": advertised_frequency(first.brand())});
            }
        }
        if options.gpu {
            let static_gpus = self.gpu_inventory.get_or_insert_with(inventory::gpus);
            let mut gpus = nvidia_gpus();
            let named: Vec<_> = gpus
                .iter()
                .filter_map(|row| row["name"].as_str().map(|s| s.to_lowercase()))
                .collect();
            gpus.extend(
                static_gpus
                    .iter()
                    .filter(|row| {
                        row["name"].as_str().is_none_or(|name| {
                            let name = name.to_lowercase();
                            !named.iter().any(|dynamic| {
                                name.contains(dynamic.as_str()) || dynamic.contains(name.as_str())
                            })
                        })
                    })
                    .cloned(),
            );
            result["gpus"] = json!(gpus);
        }
        result
    }
}

fn disk_counters(disks: &Disks) -> Vec<DiskCounter> {
    #[cfg(target_os = "linux")]
    if let Some(rows) = linux_metrics::disk_counters() {
        return rows;
    }
    #[cfg(target_os = "macos")]
    if let Some(rows) = macos_metrics::disk_counters() {
        return rows;
    }
    disks
        .iter()
        .map(|disk| {
            #[cfg(windows)]
            let name = disk.mount_point().to_string_lossy();
            #[cfg(not(windows))]
            let name = disk.name().to_string_lossy();
            let name = if name.is_empty() {
                disk.mount_point().to_string_lossy().into_owned()
            } else {
                name.into_owned()
            };
            let usage = disk.usage();
            #[cfg(windows)]
            let counts = windows_metrics::disk_counts(disk.mount_point());
            #[cfg(not(windows))]
            let counts: Option<(u64, u64)> = None;
            DiskCounter {
                name,
                read_bytes: usage.total_read_bytes,
                write_bytes: usage.total_written_bytes,
                read_count: counts.map(|value| value.0),
                write_count: counts.map(|value| value.1),
            }
        })
        .collect()
}

fn process_status(status: sysinfo::ProcessStatus) -> String {
    let raw = format!("{status:?}").to_lowercase();
    match raw.as_str() {
        "run" => "running".into(),
        "sleep" => "sleeping".into(),
        "stop" => "stopped".into(),
        "tracing" => "tracing-stop".into(),
        "uninterruptible" => "disk-sleep".into(),
        _ => raw,
    }
}

fn advertised_frequency(brand: &str) -> Option<String> {
    let suffix = brand.split_once('@')?.1.trim();
    let value = suffix.split_whitespace().next()?;
    for unit in ["GHz", "MHz"] {
        if let Some(number) = value.strip_suffix(unit) {
            if number.parse::<f64>().is_ok() {
                return Some(format!("{number} {unit}"));
            }
        }
    }
    None
}

fn valid_temperature(value: Option<f32>) -> bool {
    value.is_some_and(|temperature| {
        temperature.is_finite() && (-40.0..=150.0).contains(&temperature)
    })
}

fn round(value: f64, places: i32) -> f64 {
    let scale = 10_f64.powi(places);
    (value * scale).round() / scale
}

fn percent(used: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        round(used as f64 * 100.0 / total as f64, 1)
    }
}

fn rate(current: u64, previous: u64, elapsed: f64) -> f64 {
    round(current.saturating_sub(previous) as f64 / elapsed, 2)
}

fn read(path: &str) -> String {
    fs::read_to_string(path)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

pub fn detect_environment() -> Value {
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        std::env::consts::OS
    };
    let mut result = json!({"os": os, "kind": "host", "container": null});
    if os != "linux" {
        return result;
    }
    let group = read("/proc/self/cgroup");
    let (kind, container) = if std::env::var_os("KUBERNETES_SERVICE_HOST").is_some() {
        ("kubernetes", "kubernetes")
    } else if std::env::var_os("ATE_TARGET_ACTOR").is_some()
        || group.contains("atelet")
        || group.contains("agent-substrate")
    {
        ("ate", "ate")
    } else if Path::new("/.dockerenv").exists()
        || group.contains("docker")
        || group.contains("containerd")
    {
        ("docker", "docker")
    } else if group.contains("kubepods") {
        ("container", "kubernetes")
    } else if group.contains("podman") {
        ("container", "podman")
    } else {
        return result;
    };
    result["kind"] = json!(kind);
    result["container"] = json!(container);
    result
}

fn cgroup() -> Value {
    if !cfg!(target_os = "linux") || !Path::new("/sys/fs/cgroup").exists() {
        return Value::Null;
    }
    let mut row = Map::new();
    for (key, file) in [
        ("memory_limit_bytes", "memory.max"),
        ("memory_used_bytes", "memory.current"),
        ("swap_limit_bytes", "memory.swap.max"),
        ("swap_used_bytes", "memory.swap.current"),
        ("cpu_quota", "cpu.max"),
        ("cpu_stats", "cpu.stat"),
        ("pids_limit", "pids.max"),
        ("pids_current", "pids.current"),
    ] {
        let raw = read(&format!("/sys/fs/cgroup/{file}"));
        if !raw.is_empty() {
            row.insert(
                key.into(),
                if key == "cpu_quota" || key == "cpu_stats" {
                    json!(raw)
                } else {
                    raw.parse::<u64>().map_or(Value::Null, |v| json!(v))
                },
            );
        }
    }
    for (key, file) in [
        (
            "memory_limit_bytes",
            "/sys/fs/cgroup/memory/memory.limit_in_bytes",
        ),
        (
            "memory_used_bytes",
            "/sys/fs/cgroup/memory/memory.usage_in_bytes",
        ),
        ("cpu_quota_us", "/sys/fs/cgroup/cpu/cpu.cfs_quota_us"),
        ("cpu_period_us", "/sys/fs/cgroup/cpu/cpu.cfs_period_us"),
    ] {
        if !row.contains_key(key) {
            if let Ok(value) = read(file).parse::<i64>() {
                row.insert(key.into(), json!(value));
            }
        }
    }
    if let Some(raw) = row.get("cpu_quota").and_then(Value::as_str) {
        let parts: Vec<_> = raw.split_whitespace().collect();
        if parts.len() == 2 {
            if let (Ok(quota), Ok(period)) = (parts[0].parse::<u64>(), parts[1].parse::<u64>()) {
                if period > 0 {
                    row.insert(
                        "cpu_limit_cores".into(),
                        json!(round(quota as f64 / period as f64, 3)),
                    );
                }
            }
        }
    } else if let (Some(quota), Some(period)) = (
        row.get("cpu_quota_us").and_then(Value::as_i64),
        row.get("cpu_period_us").and_then(Value::as_i64),
    ) {
        if quota > 0 && period > 0 {
            row.insert(
                "cpu_limit_cores".into(),
                json!(round(quota as f64 / period as f64, 3)),
            );
        }
    }
    if row
        .get("memory_limit_bytes")
        .and_then(Value::as_u64)
        .is_some_and(|v| v > 1 << 60)
    {
        row.insert("memory_limit_bytes".into(), Value::Null);
    }
    if let (Some(limit), Some(used)) = (
        row.get("memory_limit_bytes").and_then(Value::as_u64),
        row.get("memory_used_bytes").and_then(Value::as_u64),
    ) {
        if limit > 0 {
            row.insert("memory_percent".into(), json!(percent(used, limit)));
        }
    }
    if row.is_empty() {
        Value::Null
    } else {
        Value::Object(row)
    }
}

fn nvidia_gpus() -> Vec<Value> {
    let Ok(nvml) = nvml_wrapper::Nvml::init() else {
        return Vec::new();
    };
    let Ok(count) = nvml.device_count() else {
        return Vec::new();
    };
    (0..count).map(|index| {
        let Ok(device) = nvml.device_by_index(index) else { return json!({"index": index, "error": "device unavailable"}); };
        let memory = device.memory_info().ok();
        let usage = device.utilization_rates().ok();
        json!({
            "index": index, "vendor": "NVIDIA", "name": device.name().ok(),
            "utilization_percent": usage.as_ref().map(|u| u.gpu),
            "memory_percent": usage.as_ref().map(|u| u.memory),
            "memory_total_bytes": memory.as_ref().map(|m| m.total),
            "memory_used_bytes": memory.as_ref().map(|m| m.used),
            "temperature_c": device.temperature(nvml_wrapper::enum_wrappers::device::TemperatureSensor::Gpu).ok(),
        })
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_has_compatible_basics() {
        let mut monitor = Monitor::new();
        let first = monitor.snapshot(&Options {
            processes: false,
            ..Options::default()
        });
        assert_eq!(first["version"], 1);
        assert!(first["host"]["name"]
            .as_str()
            .is_some_and(|s| !s.is_empty()));
        assert!(first["cpu"]["logical_count"].as_u64().unwrap_or(0) > 0);
        assert!(first["memory"]["total_bytes"].as_u64().unwrap_or(0) > 0);
        assert!(first.get("processes").is_none());
        let second = monitor.snapshot(&Options::default());
        assert!(second["process_count"].as_u64().is_some());
    }

    #[test]
    fn invalid_sensor_sentinels_are_omitted() {
        assert!(valid_temperature(Some(25.0)));
        assert!(!valid_temperature(Some(-9201.0)));
        assert!(!valid_temperature(Some(f32::NAN)));
        assert!(!valid_temperature(None));
    }
}
