//! The Wi-Fi network of the Pi, as `wpa_supplicant.conf` holds it: what a
//! factory-fresh Matter dimmer is given so that it joins the same network
//! (ACC-005). The passphrase is read when a pairing asks for it, handed to
//! the Matter stack, and never logged, stored elsewhere nor returned.

use std::path::Path;

/// Where the image keeps the network: the one set on the device first, then
/// the one built into the image.
const FILES: [&str; 2] = ["/data/network/wpa_supplicant.conf", "/etc/wpa_supplicant.conf"];

/// SSID and passphrase (empty for an open network) of the Pi's network.
pub fn load() -> Option<(String, String)> {
    FILES.iter().find_map(|file| std::fs::read_to_string(Path::new(file)).ok().and_then(|text| parse(&text)))
}

/// A value of the file: `"quoted"`, or bare (a hexadecimal SSID or key).
fn value(raw: &str) -> Option<String> {
    let raw = raw.trim();
    match raw.strip_prefix('"') {
        Some(quoted) => quoted.rfind('"').map(|end| quoted[..end].to_string()),
        None if raw.is_empty() => None,
        None => Some(raw.to_string()),
    }
}

/// A bare SSID is its bytes in hexadecimal.
fn ssid(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.starts_with('"') {
        return value(raw);
    }
    String::from_utf8(hex::decode(raw).ok()?).ok()
}

/// The network with the highest `priority`, the first one among equals. A
/// bare `psk` is the 64-digit key, which Matter takes as it is.
pub fn parse(text: &str) -> Option<(String, String)> {
    let mut best: Option<(i64, String, String)> = None;
    let mut network: Option<(Option<String>, Option<String>, bool, bool, i64)> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        if line.starts_with("network=") {
            network = Some((None, None, false, false, 0));
            continue;
        }
        let Some((name, psk, open, disabled, priority)) = network.as_mut() else { continue };
        if line == "}" {
            if let (Some(name), false) = (name.take().filter(|name| !name.is_empty() && name.len() <= 32), *disabled) {
                let key = match (psk.take(), *open) {
                    (Some(psk), _) => Some(psk),
                    (None, true) => Some(String::new()),
                    (None, false) => None,
                };
                if let Some(key) = key.filter(|_| best.as_ref().is_none_or(|(best, ..)| *priority > *best)) {
                    best = Some((*priority, name, key));
                }
            }
            network = None;
            continue;
        }
        let Some((key, raw)) = line.split_once('=') else { continue };
        match key.trim() {
            "ssid" => *name = ssid(raw),
            "psk" => *psk = value(raw),
            "key_mgmt" => *open = raw.trim() == "NONE",
            "disabled" => *disabled = raw.trim() == "1",
            "priority" => *priority = raw.trim().parse().unwrap_or(0),
            _ => {}
        }
    }
    best.map(|(_, name, key)| (name, key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_network_the_image_writes() {
        let text = "ctrl_interface=/var/run/wpa_supplicant\ncountry=FR\n\nnetwork={\n\tssid=\"Maison 2.4\"\n\tpsk=\"mot de \"passe\" = long\"\n\tkey_mgmt=WPA-PSK\n}\n";
        assert_eq!(parse(text), Some(("Maison 2.4".into(), "mot de \"passe\" = long".into())));
    }

    #[test]
    fn prefers_the_highest_priority_and_skips_what_cannot_be_joined() {
        let text = "
            network={
                ssid=\"first\"
                psk=\"first-key\"
            }
            network={
                ssid=\"disabled\"
                psk=\"x\"
                priority=9
                disabled=1
            }
            # network={ ssid=\"commented\" }
            network={
                ssid=\"enterprise\"
                key_mgmt=WPA-EAP
                priority=8
            }
            network={
                ssid=\"preferred\"
                psk=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
                priority=5
            }
        ";
        assert_eq!(
            parse(text),
            Some(("preferred".into(), "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into()))
        );
    }

    #[test]
    fn reads_an_open_network_and_a_hexadecimal_ssid() {
        assert_eq!(parse("network={\nssid=636166c3a9\nkey_mgmt=NONE\n}"), Some(("caf\u{e9}".into(), String::new())));
        assert_eq!(parse("network={\nssid=\"no key\"\n}"), None);
        assert_eq!(parse("update_config=1\n"), None);
    }
}
