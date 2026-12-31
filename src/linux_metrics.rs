use super::DiskCounter;
use serde_json::{json, Map, Value};
use std::{fs, path::Path};

pub(super) fn disk_counters() -> Option<Vec<DiskCounter>> {
    let data = fs::read_to_string("/proc/diskstats").ok()?;
    let rows = parse_diskstats(&data);
    (!rows.is_empty()).then_some(rows)
}

fn parse_diskstats(data: &str) -> Vec<DiskCounter> {
    data.lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() < 10 {
                return None;
            }
            let read_count = fields[3].parse::<u64>().ok()?;
            let read_sectors = fields[5].parse::<u64>().ok()?;
            let write_count = fields[7].parse::<u64>().ok()?;
            let write_sectors = fields[9].parse::<u64>().ok()?;
            Some(DiskCounter {
                name: fields[2].to_owned(),
                read_bytes: read_sectors.saturating_mul(512),
                write_bytes: write_sectors.saturating_mul(512),
                read_count: Some(read_count),
                write_count: Some(write_count),
            })
        })
        .collect()
}

pub(super) fn add_sensors(sensors: &mut Value) {
    let mut fans = Map::new();
    if let Ok(chips) = fs::read_dir("/sys/class/hwmon") {
        for chip in chips.flatten() {
            let path = chip.path();
            let name = read(path.join("name"))
                .unwrap_or_else(|| chip.file_name().to_string_lossy().into_owned());
            let mut rows = Vec::new();
            if let Ok(entries) = fs::read_dir(&path) {
                for entry in entries.flatten() {
                    let filename = entry.file_name().to_string_lossy().into_owned();
                    let Some(index) = filename
                        .strip_prefix("fan")
                        .and_then(|s| s.strip_suffix("_input"))
                    else {
                        continue;
                    };
                    if !index.chars().all(|c| c.is_ascii_digit()) {
                        continue;
                    }
                    let Some(current) = read(entry.path()).and_then(|s| s.parse::<u64>().ok())
                    else {
                        continue;
                    };
                    let label = read(path.join(format!("fan{index}_label"))).unwrap_or_default();
                    rows.push(json!({"label": label, "current": current}));
                }
            }
            if !rows.is_empty() {
                fans.insert(name, json!(rows));
            }
        }
    }
    if !fans.is_empty() {
        sensors["sensors_fans"] = Value::Object(fans);
    }
    if let Some(battery) = battery() {
        sensors["sensors_battery"] = battery;
    }
}

fn read(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_owned())
}

fn battery() -> Option<Value> {
    let batteries = fs::read_dir("/sys/class/power_supply").ok()?;
    for entry in batteries.flatten() {
        let path = entry.path();
        if read(path.join("type")).as_deref() != Some("Battery") {
            continue;
        }
        let percent = read(path.join("capacity")).and_then(|s| s.parse::<f64>().ok());
        let status = read(path.join("status"))?;
        let plugged = status != "Discharging";
        let seconds = if plugged {
            -2
        } else {
            let remaining = read(path.join("energy_now"))
                .or_else(|| read(path.join("charge_now")))
                .and_then(|s| s.parse::<u64>().ok());
            let rate = read(path.join("power_now"))
                .or_else(|| read(path.join("current_now")))
                .and_then(|s| s.parse::<u64>().ok());
            match (remaining, rate) {
                (Some(remaining), Some(rate)) if rate > 0 => {
                    (remaining.saturating_mul(3600) / rate) as i64
                }
                _ => -1,
            }
        };
        return Some(json!({"percent": percent, "secsleft": seconds, "power_plugged": plugged}));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diskstats_includes_operations_and_sector_bytes() {
        let rows = parse_diskstats("   8  0 sda 10 0 20 1 30 0 40 2 0 0 0\n");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "sda");
        assert_eq!(rows[0].read_bytes, 10240);
        assert_eq!(rows[0].write_bytes, 20480);
        assert_eq!(rows[0].read_count, Some(10));
        assert_eq!(rows[0].write_count, Some(30));
    }
}
