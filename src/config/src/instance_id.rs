//! One persistent installation identity shared by the single-instance gate
//! and the native media client. Never send the local ID to a server.

use std::io;
use std::path::Path;
use std::sync::OnceLock;

pub fn instance_id() -> Result<&'static str, &'static io::Error> {
    static ID: OnceLock<io::Result<String>> = OnceLock::new();
    ID.get_or_init(|| load_or_create(&jfn_paths::config_dir().join("instance.json")))
        .as_deref()
}

fn load_or_create(path: &Path) -> io::Result<String> {
    match read_instance_id(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        result => return result,
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let bytes = serde_json::to_vec_pretty(&serde_json::json!({ "instanceId": &id }))?;
    if jfn_paths::write_atomic_noclobber(path, &bytes)? {
        Ok(id)
    } else {
        // Another process created the file first. Both must use the winner.
        read_instance_id(path)
    }
}

fn read_instance_id(path: &Path) -> io::Result<String> {
    let value: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
    value
        .get("instanceId")
        .and_then(serde_json::Value::as_str)
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 64
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        })
        .map(str::to_owned)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid instance.json identity"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_stable_per_config_directory_and_preserves_existing_ids() {
        let dir = tempfile::tempdir().expect("config dir");
        let path = dir.path().join("instance.json");
        let id = load_or_create(&path).expect("create");
        assert_eq!(load_or_create(&path).expect("reopen"), id);
        assert_ne!(
            load_or_create(&dir.path().join("other.json")).expect("second install"),
            id
        );
        std::fs::write(&path, br#"{"instanceId":"old-123_xyz"}"#).expect("existing ID");
        assert_eq!(load_or_create(&path).expect("existing"), "old-123_xyz");
    }

    #[test]
    fn corrupted_identity_is_not_replaced_with_a_temporary_device() {
        let dir = tempfile::tempdir().expect("config dir");
        let path = dir.path().join("instance.json");
        let broken = br#"{"instanceId":""}"#;
        std::fs::write(&path, broken).expect("write fixture");
        assert_eq!(
            load_or_create(&path).expect_err("invalid").kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(std::fs::read(&path).expect("unchanged"), broken);
    }
}
