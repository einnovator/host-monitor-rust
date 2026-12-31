//! Windows counters that remain available when PDH CPU counters are disabled.

use std::{ffi::c_void, os::windows::ffi::OsStrExt, path::Path};

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcessorPerformance {
    idle: i64,
    kernel: i64,
    user: i64,
    dpc: i64,
    interrupt: i64,
    interrupt_count: u32,
}

#[derive(Clone, Copy)]
pub(super) struct CpuTimes {
    idle: u64,
    total: u64,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(
        class: u32,
        buffer: *mut c_void,
        length: u32,
        returned: *mut u32,
    ) -> i32;
}

pub(super) fn cpu_times() -> Option<Vec<CpuTimes>> {
    const PROCESSOR_PERFORMANCE_INFORMATION: u32 = 8;
    let mut count = std::thread::available_parallelism().ok()?.get().max(64);
    loop {
        let mut rows = vec![ProcessorPerformance::default(); count];
        let mut returned = 0u32;
        let status = unsafe {
            NtQuerySystemInformation(
                PROCESSOR_PERFORMANCE_INFORMATION,
                rows.as_mut_ptr().cast(),
                (rows.len() * size_of::<ProcessorPerformance>()) as u32,
                &mut returned,
            )
        };
        if status >= 0 {
            if returned == 0 || returned as usize % size_of::<ProcessorPerformance>() != 0 {
                return None;
            }
            rows.truncate(returned as usize / size_of::<ProcessorPerformance>());
            return Some(
                rows.into_iter()
                    .map(|row| CpuTimes {
                        idle: row.idle.max(0) as u64,
                        total: row.kernel.max(0) as u64 + row.user.max(0) as u64,
                    })
                    .collect(),
            );
        }
        if count >= 4096 {
            return None;
        }
        count = (returned as usize / size_of::<ProcessorPerformance>())
            .max(count * 2)
            .min(4096);
    }
}

pub(super) fn cpu_usage(previous: &[CpuTimes], current: &[CpuTimes]) -> Option<(f64, Vec<f64>)> {
    if previous.len() != current.len() || current.is_empty() {
        return None;
    }
    let mut busy_total = 0u64;
    let mut total = 0u64;
    let mut per_core = Vec::with_capacity(current.len());
    for (old, now) in previous.iter().zip(current) {
        let delta = now.total.checked_sub(old.total)?;
        let idle = now.idle.checked_sub(old.idle)?;
        if delta == 0 {
            return None;
        }
        let busy = delta.saturating_sub(idle);
        busy_total += busy;
        total += delta;
        per_core.push(super::round(100.0 * busy as f64 / delta as f64, 1));
    }
    Some((
        super::round(100.0 * busy_total as f64 / total as f64, 1),
        per_core,
    ))
}

#[repr(C)]
#[derive(Default)]
struct DiskPerformance {
    bytes_read: i64,
    bytes_written: i64,
    read_time: i64,
    write_time: i64,
    idle_time: i64,
    read_count: u32,
    write_count: u32,
    queue_depth: u32,
    split_count: u32,
    query_time: i64,
    storage_device_number: u32,
    storage_manager_name: [u16; 8],
}

#[repr(C)]
#[derive(Default)]
struct SystemPowerStatus {
    ac_line_status: u8,
    battery_flag: u8,
    battery_life_percent: u8,
    system_status_flag: u8,
    battery_life_time: u32,
    battery_full_life_time: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *mut c_void,
        creation: u32,
        flags: u32,
        template: *mut c_void,
    ) -> *mut c_void;
    fn DeviceIoControl(
        handle: *mut c_void,
        code: u32,
        input: *mut c_void,
        input_len: u32,
        output: *mut c_void,
        output_len: u32,
        returned: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn GetSystemPowerStatus(status: *mut SystemPowerStatus) -> i32;
}

pub(super) fn battery() -> Option<serde_json::Value> {
    let mut status = SystemPowerStatus::default();
    if unsafe { GetSystemPowerStatus(&mut status) } == 0 || status.battery_flag & 128 != 0 {
        return None;
    }
    let plugged = status.ac_line_status == 1;
    let seconds_left = if plugged {
        -2
    } else if status.battery_life_time == u32::MAX {
        -1
    } else {
        status.battery_life_time as i64
    };
    Some(serde_json::json!({
        "percent": (status.battery_life_percent != 255).then_some(status.battery_life_percent),
        "secsleft": seconds_left,
        "power_plugged": plugged,
    }))
}

pub(super) fn disk_counts(mount: &Path) -> Option<(u64, u64)> {
    let mount = mount.to_str()?;
    let drive = mount.get(..2)?;
    if !drive.ends_with(':') {
        return None;
    }
    let path: Vec<u16> = std::ffi::OsStr::new(&format!(r"\\.\{drive}"))
        .encode_wide()
        .chain(Some(0))
        .collect();
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            0,
            3,
            std::ptr::null_mut(),
            3,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle as isize == -1 {
        return None;
    }
    let mut data = DiskPerformance::default();
    let mut returned = 0u32;
    let success = unsafe {
        DeviceIoControl(
            handle,
            0x0007_0020,
            std::ptr::null_mut(),
            0,
            (&mut data as *mut DiskPerformance).cast(),
            size_of::<DiskPerformance>() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    unsafe {
        CloseHandle(handle);
    }
    (success != 0 && returned as usize >= size_of::<DiskPerformance>())
        .then_some((data.read_count as u64, data.write_count as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_usage_uses_idle_time_within_kernel_time() {
        let before = [
            CpuTimes {
                idle: 100,
                total: 200,
            },
            CpuTimes {
                idle: 50,
                total: 100,
            },
        ];
        let after = [
            CpuTimes {
                idle: 140,
                total: 300,
            },
            CpuTimes {
                idle: 130,
                total: 200,
            },
        ];
        assert_eq!(cpu_usage(&before, &after), Some((40.0, vec![60.0, 20.0])));
    }
}
