use std::{fs, path::Path, process::Command as StdCommand, time::Duration};

use chrono::{DateTime, Local};
use sysinfo::{
    CpuRefreshKind, Disks, InterfaceOperationalState, MemoryRefreshKind, Networks,
    ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System,
};

/// Parsed sensor reading from `/sys/class/hwmon`.
#[derive(Clone, Debug, PartialEq)]
pub enum SensorReading {
    TempC(f64),
    PowerW(f64),
    FreqMhz(f64),
}

impl SensorReading {
    const fn sort_rank(&self) -> u8 {
        match self {
            Self::TempC(_) => 0,
            Self::PowerW(_) => 1,
            Self::FreqMhz(_) => 2,
        }
    }
}

/// A single hardware monitor entry.
#[derive(Clone, Debug, PartialEq)]
pub struct HwmonEntry {
    pub chip: String,
    pub label: String,
    pub reading: SensorReading,
}

/// Summary of a mounted filesystem.
#[derive(Clone, Debug)]
pub struct DiskSnapshot {
    pub mount_point: String,
    pub fs_type: String,
    pub used_bytes: u64,
    pub total_bytes: u64,
}

/// Summary of an active non-loopback network interface.
#[derive(Clone, Debug)]
pub struct NetSnapshot {
    pub name: String,
    pub ips: Vec<String>,
}

/// Summary of a running process.
#[derive(Clone, Debug)]
pub struct ProcessSnapshot {
    pub pid: u32,
    pub name: String,
    pub cpu_percent: f32,
    pub memory_bytes: u64,
}

/// Summarized primary hardware temperatures in °C.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeyTemps {
    pub cpu_c: Option<f64>,
    pub gpu_c: Option<f64>,
}

/// Extract primary CPU and GPU temperatures from hwmon entries.
pub fn extract_key_temps(sensors: &[HwmonEntry]) -> KeyTemps {
    let mut keys = KeyTemps::default();
    for entry in sensors {
        let SensorReading::TempC(temp) = entry.reading else {
            continue;
        };
        let chip = entry.chip.as_str();
        let label = entry.label.as_str();

        if keys.cpu_c.is_none()
            && (matches!(chip, "k10temp" | "coretemp" | "zenpower" | "cpu_thermal")
                || label.eq_ignore_ascii_case("Tctl")
                || label.eq_ignore_ascii_case("Tdie")
                || label.starts_with("Package"))
        {
            keys.cpu_c = Some(temp);
        } else if keys.gpu_c.is_none()
            && (matches!(chip, "amdgpu" | "nouveau" | "radeon" | "nvidia")
                || label.eq_ignore_ascii_case("edge"))
        {
            keys.gpu_c = Some(temp);
        }
    }
    keys
}

/// Complete host telemetry snapshot.
#[derive(Clone, Debug)]
pub struct SystemSnapshot {
    pub timestamp: DateTime<Local>,
    pub hostname: String,
    pub os_name: String,
    pub kernel_version: String,
    pub uptime_secs: u64,
    pub cpu_brand: String,
    pub cpu_cores: usize,
    pub cpu_usage_percent: f32,
    pub load_avg: (f64, f64, f64),
    pub mem_used_bytes: u64,
    pub mem_total_bytes: u64,
    pub swap_used_bytes: u64,
    pub swap_total_bytes: u64,
    pub disks: Vec<DiskSnapshot>,
    pub networks: Vec<NetSnapshot>,
    pub sensors: Vec<HwmonEntry>,
    pub top_processes: Vec<ProcessSnapshot>,
}

/// Context describing why the bot is shutting down.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShutdownReason {
    SystemShutdownOrReboot,
    ServiceStoppedOrKilled,
}

/// Collect full host telemetry without blocking the async executor.
pub async fn collect_snapshot_async(include_processes: bool) -> SystemSnapshot {
    tokio::task::spawn_blocking(move || collect_snapshot(include_processes))
        .await
        .unwrap_or_else(|_| collect_snapshot(include_processes))
}

/// Collect a synchronous host telemetry snapshot.
pub fn collect_snapshot(include_processes: bool) -> SystemSnapshot {
    let mut refresh = RefreshKind::nothing()
        .with_cpu(CpuRefreshKind::everything())
        .with_memory(MemoryRefreshKind::everything());
    if include_processes {
        refresh = refresh.with_processes(ProcessRefreshKind::nothing().with_cpu().with_memory());
    }

    let mut sys = match System::new_with_specifics(refresh) {
        Ok(mut sys) => {
            // Two CPU samples separated by MINIMUM_CPU_UPDATE_INTERVAL produce accurate usage percentages.
            std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
            sys.refresh_cpu_usage();
            if include_processes {
                sys.refresh_processes_specifics(
                    ProcessesToUpdate::All,
                    true,
                    ProcessRefreshKind::nothing().with_cpu().with_memory(),
                );
            }
            Some(sys)
        }
        Err(_) => None,
    };

    let hostname = System::host_name().unwrap_or_else(|_| "unknown".to_string());
    let os_name = System::long_os_version().unwrap_or_else(|_| "Arch Linux".to_string());
    let kernel_version = System::kernel_version().unwrap_or_else(|_| "unknown".to_string());
    let uptime_secs = System::uptime().unwrap_or(0);
    let load = System::load_average().unwrap_or(sysinfo::LoadAvg {
        one: 0.0,
        five: 0.0,
        fifteen: 0.0,
    });

    let (
        cpu_brand,
        cpu_cores,
        cpu_usage_percent,
        mem_used_bytes,
        mem_total_bytes,
        swap_used_bytes,
        swap_total_bytes,
        top_processes,
    ) = if let Some(ref mut sys) = sys {
        let cpus = sys.cpus();
        let cpu_cores = cpus.len();
        let cpu_brand = cpus
            .first()
            .map(|c| c.brand().trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Unknown CPU".to_string());
        let cpu_usage_percent = sys.global_cpu_usage();

        let top_processes = if include_processes {
            let mut procs: Vec<ProcessSnapshot> = sys
                .processes()
                .values()
                .map(|p| ProcessSnapshot {
                    pid: p.pid().as_u32(),
                    name: p.name().to_string_lossy().into_owned(),
                    cpu_percent: p.cpu_usage(),
                    memory_bytes: p.memory(),
                })
                .collect();
            procs.sort_by(|a, b| {
                b.cpu_percent
                    .total_cmp(&a.cpu_percent)
                    .then_with(|| b.memory_bytes.cmp(&a.memory_bytes))
            });
            procs.truncate(8);
            procs
        } else {
            Vec::new()
        };

        (
            cpu_brand,
            cpu_cores,
            cpu_usage_percent,
            sys.used_memory(),
            sys.total_memory(),
            sys.used_swap(),
            sys.total_swap(),
            top_processes,
        )
    } else {
        ("Unknown CPU".to_string(), 0, 0.0, 0, 0, 0, 0, Vec::new())
    };

    let disks = collect_disks();
    let networks = collect_networks();
    let sensors = read_hwmon_dir(Path::new("/sys/class/hwmon"));

    SystemSnapshot {
        timestamp: Local::now(),
        hostname,
        os_name,
        kernel_version,
        uptime_secs,
        cpu_brand,
        cpu_cores,
        cpu_usage_percent,
        load_avg: (load.one, load.five, load.fifteen),
        mem_used_bytes,
        mem_total_bytes,
        swap_used_bytes,
        swap_total_bytes,
        disks,
        networks,
        sensors,
        top_processes,
    }
}

fn collect_disks() -> Vec<DiskSnapshot> {
    let Ok(disks) = Disks::new_with_refreshed_list() else {
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for disk in &disks {
        let mount = disk.mount_point().to_string_lossy().into_owned();
        let keep_mount = mount == "/"
            || mount.starts_with("/home")
            || mount.starts_with("/media")
            || mount.starts_with("/mnt");
        if disk.total_space() == 0 || !keep_mount || !seen.insert(mount.clone()) {
            continue;
        }
        let total = disk.total_space();
        let used = total.saturating_sub(disk.available_space());
        out.push(DiskSnapshot {
            mount_point: mount,
            fs_type: disk.file_system().to_string_lossy().into_owned(),
            used_bytes: used,
            total_bytes: total,
        });
    }
    out.sort_by(|a, b| a.mount_point.cmp(&b.mount_point));
    out
}

fn collect_networks() -> Vec<NetSnapshot> {
    let Ok(networks) = Networks::new_with_refreshed_list() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, data) in &networks {
        let name_str = name.to_string_lossy().into_owned();
        if name_str == "lo" {
            continue;
        }
        let is_up = matches!(data.operational_state(), InterfaceOperationalState::Up);
        if !is_up {
            continue;
        }
        // Prefer non-link-local IPv4 addresses for clean status summaries.
        let mut ips: Vec<String> = data
            .ip_networks()
            .iter()
            .filter(|ip| ip.addr.is_ipv4())
            .map(|ip| ip.addr.to_string())
            .collect();
        if ips.is_empty() {
            ips = data
                .ip_networks()
                .iter()
                .map(|ip| ip.addr.to_string())
                .filter(|s| !s.starts_with("fe80:"))
                .collect();
        }
        if !ips.is_empty() {
            out.push(NetSnapshot {
                name: name_str,
                ips,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Read temperature, power, and clock sensors from Linux `hwmon` sysfs.
pub fn read_hwmon_dir(base: &Path) -> Vec<HwmonEntry> {
    let Ok(entries) = fs::read_dir(base) else {
        return Vec::new();
    };

    let mut hwmon_paths: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    hwmon_paths.sort();

    let mut out = Vec::new();
    for dir in hwmon_paths {
        let chip = read_trimmed(&dir.join("name")).unwrap_or_else(|| {
            dir.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "hwmon".to_string())
        });

        let Ok(files) = fs::read_dir(&dir) else {
            continue;
        };
        let mut attr_names: Vec<String> = files
            .filter_map(Result::ok)
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        attr_names.sort();

        for attr in attr_names {
            if let Some(prefix) = attr.strip_suffix("_input") {
                let Some(raw) = read_trimmed(&dir.join(&attr)) else {
                    continue;
                };
                let Ok(val) = raw.parse::<i64>() else {
                    continue;
                };
                let label = read_trimmed(&dir.join(format!("{prefix}_label")))
                    .unwrap_or_else(|| prefix.to_string());

                let reading = if prefix.starts_with("temp") {
                    SensorReading::TempC(val as f64 / 1000.0)
                } else if prefix.starts_with("power") {
                    SensorReading::PowerW(val as f64 / 1_000_000.0)
                } else if prefix.starts_with("freq") {
                    SensorReading::FreqMhz(val as f64 / 1_000_000.0)
                } else {
                    continue;
                };

                out.push(HwmonEntry {
                    chip: chip.clone(),
                    label,
                    reading,
                });
            }
        }
    }

    out.sort_by(|a, b| {
        a.chip
            .cmp(&b.chip)
            .then_with(|| a.reading.sort_rank().cmp(&b.reading.sort_rank()))
            .then_with(|| a.label.cmp(&b.label))
    });

    out
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Detect whether systemd is currently performing a system-wide shutdown/reboot.
pub fn detect_shutdown_reason() -> ShutdownReason {
    let output = StdCommand::new("systemctl")
        .arg("is-system-running")
        .output();

    if let Ok(out) = output {
        let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if state == "stopping" {
            return ShutdownReason::SystemShutdownOrReboot;
        }
    }
    ShutdownReason::ServiceStoppedOrKilled
}

/// Format seconds into a compact human-readable duration (`1d 02h 03m 04s`).
pub fn format_duration(total_secs: u64) -> String {
    let days = total_secs / 86_400;
    let hours = (total_secs % 86_400) / 3_600;
    let mins = (total_secs % 3_600) / 60;
    let secs = total_secs % 60;

    if days > 0 {
        format!("{days}d {hours:02}h {mins:02}m {secs:02}s")
    } else if hours > 0 {
        format!("{hours}h {mins:02}m {secs:02}s")
    } else if mins > 0 {
        format!("{mins}m {secs:02}s")
    } else {
        format!("{secs}s")
    }
}

/// Format bytes into GiB/MiB cleanly.
pub fn format_bytes(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB)
    } else {
        format!("{:.0} MiB", bytes as f64 / MIB)
    }
}

/// Quick async sensor-only snapshot for fast shutdown notifications.
pub async fn collect_shutdown_snapshot() -> SystemSnapshot {
    // Keep shutdown collection fast so systemd stop completes well under TimeoutStopSec.
    tokio::time::timeout(Duration::from_secs(2), collect_snapshot_async(false))
        .await
        .unwrap_or_else(|_| SystemSnapshot {
            timestamp: Local::now(),
            hostname: System::host_name().unwrap_or_else(|_| "unknown".to_string()),
            os_name: "Arch Linux".to_string(),
            kernel_version: System::kernel_version().unwrap_or_else(|_| "unknown".to_string()),
            uptime_secs: System::uptime().unwrap_or(0),
            cpu_brand: String::new(),
            cpu_cores: 0,
            cpu_usage_percent: 0.0,
            load_avg: (0.0, 0.0, 0.0),
            mem_used_bytes: 0,
            mem_total_bytes: 0,
            swap_used_bytes: 0,
            swap_total_bytes: 0,
            disks: Vec::new(),
            networks: Vec::new(),
            sensors: read_hwmon_dir(Path::new("/sys/class/hwmon")),
            top_processes: Vec::new(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_durations_cleanly() {
        assert_eq!(format_duration(42), "42s");
        assert_eq!(format_duration(125), "2m 05s");
        assert_eq!(format_duration(3_665), "1h 01m 05s");
        assert_eq!(format_duration(90_061), "1d 01h 01m 01s");
    }

    #[test]
    fn formats_bytes_cleanly() {
        assert_eq!(format_bytes(512 * 1024 * 1024), "512 MiB");
        assert_eq!(format_bytes(16 * 1024 * 1024 * 1024), "16.0 GiB");
    }

    #[test]
    fn parses_mock_hwmon_directory() {
        let tmp = std::env::temp_dir().join(format!("specter_hwmon_test_{}", std::process::id()));
        let hw0 = tmp.join("hwmon0");
        fs::create_dir_all(&hw0).unwrap();
        fs::write(hw0.join("name"), "k10temp\n").unwrap();
        fs::write(hw0.join("temp1_label"), "Tctl\n").unwrap();
        fs::write(hw0.join("temp1_input"), "51400\n").unwrap();
        fs::write(hw0.join("power1_label"), "PPT\n").unwrap();
        fs::write(hw0.join("power1_input"), "29000000\n").unwrap();
        fs::write(hw0.join("freq1_label"), "sclk\n").unwrap();
        fs::write(hw0.join("freq1_input"), "400000000\n").unwrap();

        let entries = read_hwmon_dir(&tmp);
        fs::remove_dir_all(&tmp).ok();

        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].chip, "k10temp");
        assert_eq!(entries[0].label, "Tctl");
        assert_eq!(entries[0].reading, SensorReading::TempC(51.4));
        assert_eq!(entries[1].reading, SensorReading::PowerW(29.0));
        assert_eq!(entries[2].reading, SensorReading::FreqMhz(400.0));
    }

    #[test]
    fn extracts_cpu_and_gpu_key_temps() {
        let sensors = vec![
            HwmonEntry {
                chip: "acpitz".to_string(),
                label: "temp1".to_string(),
                reading: SensorReading::TempC(16.8),
            },
            HwmonEntry {
                chip: "amdgpu".to_string(),
                label: "edge".to_string(),
                reading: SensorReading::TempC(46.0),
            },
            HwmonEntry {
                chip: "k10temp".to_string(),
                label: "Tctl".to_string(),
                reading: SensorReading::TempC(57.2),
            },
        ];

        let keys = extract_key_temps(&sensors);
        assert_eq!(keys.cpu_c, Some(57.2));
        assert_eq!(keys.gpu_c, Some(46.0));
    }
}
