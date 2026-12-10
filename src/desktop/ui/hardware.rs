use std::{collections::BTreeSet, fs, path::Path};

pub(super) fn summary() -> String {
    let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let processor = processor_name(&cpuinfo).unwrap_or(std::env::consts::ARCH);
    let memory = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|meminfo| memory_gib(&meminfo))
        .map_or_else(
            || "RAM information unavailable".to_owned(),
            |gib| format!("{gib:.1} GiB RAM"),
        );
    let graphics = graphics_devices(Path::new("/sys/class/drm"));
    let graphics = if graphics.is_empty() {
        "Graphics information unavailable".to_owned()
    } else {
        format!("Graphics · {}", graphics.join(", "))
    };
    format!(
        "{processor} · {memory}\n{graphics}\nGPU offload depends on Ollama and the selected model."
    )
}

fn processor_name(cpuinfo: &str) -> Option<&str> {
    ["model name", "Processor", "Hardware"]
        .into_iter()
        .find_map(|key| {
            cpuinfo
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find_map(|(field, value)| {
                    let value = value.trim();
                    (field.trim() == key && !value.is_empty()).then_some(value)
                })
        })
}

fn memory_gib(meminfo: &str) -> Option<f64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?;
    let mut fields = line.split_whitespace();
    let kib = fields.next()?.parse::<u64>().ok()?;
    (kib > 0 && fields.next() == Some("kB")).then_some(kib as f64 / (1024.0 * 1024.0))
}

fn graphics_devices(drm: &Path) -> Vec<String> {
    let Ok(nodes) = fs::read_dir(drm) else {
        return Vec::new();
    };
    nodes
        .flatten()
        .filter(|node| node.file_name().to_str().is_some_and(is_graphics_node))
        .filter_map(|node| node.path().join("device").canonicalize().ok())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(|device| graphics_name(&device))
        .collect()
}

fn is_graphics_node(name: &str) -> bool {
    name.strip_prefix("renderD")
        .or_else(|| name.strip_prefix("card"))
        .is_some_and(|index| !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()))
}

fn graphics_name(device: &Path) -> Option<String> {
    if let Ok(name) = fs::read_to_string(device.join("product_name")) {
        let name = name.trim();
        if !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    let vendor = fs::read_to_string(device.join("vendor")).unwrap_or_default();
    let vendor = match vendor.trim() {
        "0x1002" => Some("AMD"),
        "0x10de" => Some("NVIDIA"),
        "0x8086" => Some("Intel"),
        _ => None,
    };
    let driver = fs::read_link(device.join("driver"))
        .ok()
        .and_then(|link| link.file_name()?.to_str().map(str::to_owned));
    match (vendor, driver) {
        (Some(vendor), Some(driver)) => Some(format!("{vendor} ({driver})")),
        (Some(vendor), None) => Some(vendor.to_owned()),
        (None, driver) => driver,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_processor_names_without_using_cpu_indices() {
        assert_eq!(
            processor_name("processor : 0\nmodel name : Example CPU\n"),
            Some("Example CPU")
        );
        assert_eq!(
            processor_name("processor : 0\nHardware : Example SoC"),
            Some("Example SoC")
        );
        assert_eq!(processor_name("processor : 0"), None);
    }

    #[test]
    fn formats_total_ram_in_binary_units() {
        assert_eq!(
            memory_gib("MemTotal: 16384000 kB\nMemFree: 4096 kB\n"),
            Some(15.625)
        );
        assert_eq!(memory_gib("MemFree: 4096 kB\n"), None);
        assert_eq!(memory_gib("MemTotal: 16 MB\n"), None);
    }

    #[test]
    fn identifies_drm_devices_without_treating_connectors_as_gpus() {
        assert!(is_graphics_node("card12"));
        assert!(is_graphics_node("renderD128"));
        assert!(!is_graphics_node("card1-HDMI-A-1"));
        assert!(!is_graphics_node("card"));
        assert!(!is_graphics_node("version"));
    }
}
