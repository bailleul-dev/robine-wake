//! What survives a restart: the controller's fabric (its root certificate,
//! its own certificate and key) and the dimmer it commissioned.
//!
//! The file holds a private key: it is written with mode 0600, never
//! exported, and removing it is how the pairing is forgotten.

use std::fs;
use std::io::{self, Write};
use std::net::{Ipv6Addr, SocketAddrV6};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde_json::{json, Value};

#[derive(Clone, PartialEq)]
pub struct Stored {
    /// Root certificate of the fabric, as Matter TLV.
    pub rcac: Vec<u8>,
    /// Operational certificate of the controller, as Matter TLV.
    pub noc: Vec<u8>,
    /// Operational private key of the controller.
    pub key: Vec<u8>,
    /// Identity protection key of the fabric.
    pub ipk: Vec<u8>,
    pub node_id: u64,
    pub endpoint: u16,
    /// The slot the dimmer gave our fabric: what `RemoveFabric` takes.
    pub device_fabric_index: u8,
    pub min_level: Option<u8>,
    pub max_level: Option<u8>,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    /// Where the dimmer last answered, for when mDNS stays silent.
    pub address: Option<SocketAddrV6>,
}

fn bytes(value: &Value, key: &str) -> Option<Vec<u8>> {
    hex::decode(value.get(key)?.as_str()?).ok().filter(|bytes| !bytes.is_empty())
}

fn number<T: TryFrom<u64>>(value: &Value, key: &str) -> Option<T> {
    T::try_from(value.get(key)?.as_u64()?).ok()
}

impl Stored {
    fn to_json(&self) -> Value {
        json!({
            "version": 1,
            "fabric": {
                "rcac": hex::encode(&self.rcac),
                "noc": hex::encode(&self.noc),
                "key": hex::encode(&self.key),
                "ipk": hex::encode(&self.ipk),
            },
            "device": {
                "node_id": self.node_id,
                "endpoint": self.endpoint,
                "fabric_index": self.device_fabric_index,
                "min_level": self.min_level,
                "max_level": self.max_level,
                "vendor_id": self.vendor_id,
                "product_id": self.product_id,
                "address": self.address.map(|address| json!({
                    "ip": address.ip().to_string(),
                    "port": address.port(),
                    "scope_id": address.scope_id(),
                })),
            },
        })
    }

    fn from_json(value: &Value) -> Option<Stored> {
        let fabric = value.get("fabric")?;
        let device = value.get("device")?;
        let address = device.get("address").filter(|address| !address.is_null()).and_then(|address| {
            let ip: Ipv6Addr = address.get("ip")?.as_str()?.parse().ok()?;
            Some(SocketAddrV6::new(ip, number(address, "port")?, 0, number(address, "scope_id").unwrap_or(0)))
        });
        Some(Stored {
            rcac: bytes(fabric, "rcac")?,
            noc: bytes(fabric, "noc")?,
            key: bytes(fabric, "key")?,
            ipk: bytes(fabric, "ipk")?,
            node_id: number(device, "node_id")?,
            endpoint: number(device, "endpoint")?,
            device_fabric_index: number(device, "fabric_index")?,
            min_level: number(device, "min_level"),
            max_level: number(device, "max_level"),
            vendor_id: number(device, "vendor_id"),
            product_id: number(device, "product_id"),
            address,
        })
    }
}

/// The pairing on disk; a file that does not read is no pairing.
pub fn load(path: &Path) -> Option<Stored> {
    let text = fs::read_to_string(path).ok()?;
    Stored::from_json(&serde_json::from_str(&text).ok()?)
}

/// Written beside the file then renamed over it, so that a power cut leaves
/// the old pairing or the new one.
pub fn save(path: &Path, stored: &Stored) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let partial = path.with_extension("json.partial");
    let _ = fs::remove_file(&partial);
    {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&partial)?;
        file.write_all(stored.to_json().to_string().as_bytes())?;
        file.sync_all()?;
    }
    fs::rename(&partial, path)
}

pub fn remove(path: &Path) {
    let _ = fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn stored() -> Stored {
        Stored {
            rcac: vec![1, 2, 3],
            noc: vec![4, 5],
            key: vec![6; 32],
            ipk: vec![7; 16],
            node_id: 112_234,
            endpoint: 1,
            device_fabric_index: 2,
            min_level: Some(1),
            max_level: None,
            vendor_id: Some(0x1321),
            product_id: None,
            address: Some(SocketAddrV6::new("fe80::1".parse().unwrap(), 5540, 0, 3)),
        }
    }

    #[test]
    fn a_pairing_reads_back_as_it_was_written_and_only_its_owner_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deep").join("matter.json");
        assert!(load(&path).is_none());
        save(&path, &stored()).unwrap();
        assert!(load(&path) == Some(stored()));
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

        remove(&path);
        assert!(load(&path).is_none());
    }

    #[test]
    fn a_broken_file_is_no_pairing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("matter.json");
        fs::write(&path, "{\"fabric\":{\"rcac\":\"zz\"}}").unwrap();
        assert!(load(&path).is_none());
        fs::write(&path, "not json").unwrap();
        assert!(load(&path).is_none());
    }
}
