//! The service files of the host agent and its helper.

/// The values of `key` in one section of a unit file.
fn values<'a>(unit: &'a str, section: &str, key: &str) -> Vec<&'a str> {
    let mut current = "";
    let mut values = Vec::new();
    for line in unit.lines() {
        if line.starts_with('[') {
            current = line;
        } else if let Some((name, value)) = line.split_once('=') {
            if current == section && name == key {
                values.push(value);
            }
        }
    }
    values
}

/// systemd reads the start limit only from `[Unit]`, and ignores it elsewhere.
#[test]
fn both_services_are_started_again_for_as_long_as_they_fail() {
    for unit in [
        include_str!("../../systemd/motor-host.service"),
        include_str!("../../../motor-vm-helper/systemd/motor-vm-helper.service"),
    ] {
        assert_eq!(values(unit, "[Unit]", "StartLimitIntervalSec"), ["0"]);
        assert_eq!(values(unit, "[Service]", "Restart"), ["on-failure"]);
        assert_eq!(values(unit, "[Service]", "RestartSec"), ["5"]);
    }
}
