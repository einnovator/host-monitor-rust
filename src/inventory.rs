use serde_json::{json, Value};
use std::{
    io::Read,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub(super) fn gpus() -> Vec<Value> {
    #[cfg(windows)]
    {
        return windows_gpus();
    }
    #[cfg(target_os = "linux")]
    {
        return linux_gpus();
    }
    #[cfg(target_os = "macos")]
    {
        return macos_gpus();
    }
    #[allow(unreachable_code)]
    Vec::new()
}

fn output_with_timeout(command: &mut Command, timeout: Duration) -> Option<Vec<u8>> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).ok()?;
        Some(bytes)
    });
    let start = Instant::now();
    let success = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if start.elapsed() < timeout => thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    let bytes = reader.join().ok()??;
    success.then_some(bytes)
}

#[cfg(windows)]
fn windows_gpus() -> Vec<Value> {
    const SCRIPT: &str = r#"$root='HKLM:\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}'; @(Get-ChildItem $root -ErrorAction SilentlyContinue | ForEach-Object { Get-ItemProperty $_.PSPath -ErrorAction SilentlyContinue | Select-Object DriverDesc,ProviderName,DriverVersion } | Where-Object DriverDesc) | ConvertTo-Json -Compress"#;
    let Some(bytes) = output_with_timeout(
        Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT]),
        Duration::from_secs(8),
    ) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let entries = if let Some(array) = value.as_array() {
        array.clone()
    } else {
        vec![value]
    };
    entries
        .into_iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let name = entry["DriverDesc"].as_str()?.trim();
            if name.is_empty() {
                return None;
            }
            Some(json!({
                "index": index, "name": name,
                "vendor": entry["ProviderName"],
                "driver_version": entry["DriverVersion"],
                "driver": "Windows registry",
            }))
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn linux_gpus() -> Vec<Value> {
    let bytes = output_with_timeout(Command::new("lspci").arg("-mm"), Duration::from_secs(3));
    let mut rows = bytes.map(|bytes| {
        String::from_utf8_lossy(&bytes).lines().filter_map(|line| {
            let parts: Vec<_> = line.split('"').collect();
            if parts.len() < 6 || !matches!(parts[1], "VGA compatible controller" | "3D controller" | "Display controller") { return None; }
            let name = format!("{} {}", parts[3], parts[5]).trim().to_owned();
            Some(json!({"index": 0, "name": name, "vendor": parts[3], "driver": "PCI inventory"}))
        }).collect::<Vec<_>>()
    }).unwrap_or_default();
    if rows.is_empty() {
        rows = linux_drm_gpus();
    }
    for (index, row) in rows.iter_mut().enumerate() {
        row["index"] = json!(index);
    }
    rows
}

#[cfg(target_os = "linux")]
fn linux_drm_gpus() -> Vec<Value> {
    let mut rows = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return rows;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("card") || !name[4..].chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let path = entry.path().join("device");
        let (Ok(vendor), Ok(device)) = (
            std::fs::read_to_string(path.join("vendor")),
            std::fs::read_to_string(path.join("device")),
        ) else {
            continue;
        };
        let vendor = vendor.trim().trim_start_matches("0x");
        let device = device.trim().trim_start_matches("0x");
        let vendor_name = match vendor.to_ascii_lowercase().as_str() {
            "8086" => "Intel",
            "10de" => "NVIDIA",
            "1002" => "AMD",
            _ => "PCI",
        };
        let index = rows.len();
        rows.push(json!({"index": index, "name": format!("{vendor_name} GPU {vendor}:{device}"), "vendor": vendor_name, "driver": "sysfs"}));
    }
    rows
}

#[cfg(target_os = "macos")]
fn macos_gpus() -> Vec<Value> {
    let Some(bytes) = output_with_timeout(
        Command::new("system_profiler").args(["SPDisplaysDataType", "-json"]),
        Duration::from_secs(8),
    ) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    value["SPDisplaysDataType"].as_array().into_iter().flatten().enumerate().filter_map(|(index, row)| {
        let name = row["sppci_model"].as_str().or_else(|| row["_name"].as_str())?;
        let vendor = row["spdisplays_vendor"].as_str().and_then(|s| s.contains("Apple").then_some("Apple"));
        let cores = row["sppci_cores"].as_str().and_then(|s| s.parse::<u64>().ok());
        Some(json!({"index": index, "name": name, "vendor": vendor, "cores": cores, "driver": "system_profiler"}))
    }).collect()
}
