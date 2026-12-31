use super::DiskCounter;
use serde_json::{json, Value};
use std::process::Command;

pub(super) fn disk_counters() -> Option<Vec<DiskCounter>> {
    let output = Command::new("sh")
        .args([
            "-c",
            "ioreg -r -c IOBlockStorageDriver -k Statistics -a | plutil -convert json -o - -",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let devices: Value = serde_json::from_slice(&output.stdout).ok()?;
    let disk_names = physical_disk_names();
    let mut rows = Vec::new();
    for device in devices.as_array()? {
        let stats = &device["Statistics"];
        let (Some(read_bytes), Some(write_bytes), Some(read_count), Some(write_count)) = (
            stats["Bytes (Read)"].as_u64(),
            stats["Bytes (Write)"].as_u64(),
            stats["Operations (Read)"].as_u64(),
            stats["Operations (Write)"].as_u64(),
        ) else {
            continue;
        };
        if read_bytes == 0 && write_bytes == 0 && read_count == 0 && write_count == 0 {
            continue;
        }
        let index = rows.len();
        rows.push(DiskCounter {
            name: disk_names
                .get(index)
                .cloned()
                .unwrap_or_else(|| format!("disk{index}")),
            read_bytes,
            write_bytes,
            read_count: Some(read_count),
            write_count: Some(write_count),
        });
    }
    (!rows.is_empty()).then_some(rows)
}

fn physical_disk_names() -> Vec<String> {
    let Ok(output) = Command::new("sh")
        .args(["-c", "diskutil list -plist | plutil -convert json -o - -"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let Ok(data) = serde_json::from_slice::<Value>(&output.stdout) else {
        return Vec::new();
    };
    data["AllDisksAndPartitions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            row["Content"]
                .as_str()
                .filter(|content| content.ends_with("_partition_scheme"))?;
            row["DeviceIdentifier"].as_str().map(str::to_owned)
        })
        .collect()
}

pub(super) fn add_sensors(sensors: &mut Value) {
    let Ok(output) = Command::new("pmset").args(["-g", "batt"]).output() else {
        return;
    };
    if !output.status.success() {
        return;
    }
    let content = String::from_utf8_lossy(&output.stdout);
    let Some(battery) = parse_battery(&content) else {
        return;
    };
    sensors["sensors_battery"] = battery;
}

fn parse_battery(content: &str) -> Option<Value> {
    let line = content
        .lines()
        .find(|line| line.contains("InternalBattery"))?;
    let before_percent = line.split('%').next()?;
    let digits: String = before_percent
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    let percent = digits.parse::<u8>().ok()?;
    let plugged = content.lines().next()?.contains("AC Power");
    let seconds = if plugged {
        -2
    } else {
        line.split_whitespace()
            .find_map(|part| {
                let (hours, minutes) = part.split_once(':')?;
                Some(hours.parse::<i64>().ok()? * 3600 + minutes.parse::<i64>().ok()? * 60)
            })
            .unwrap_or(-1)
    };
    Some(json!({"percent": percent, "secsleft": seconds, "power_plugged": plugged}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pmset_battery_matches_psutil_shape() {
        let value = parse_battery("Now drawing from 'Battery Power'\n -InternalBattery-0 (id=1)\t68%; discharging; 3:20 remaining\n").unwrap();
        assert_eq!(value["percent"], 68);
        assert_eq!(value["secsleft"], 12000);
        assert_eq!(value["power_plugged"], false);
    }
}
