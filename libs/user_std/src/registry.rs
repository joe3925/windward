use crate::Error;
use crate::service::Result;
use alloc::vec::Vec;
pub use registry_format::Key;
use registry_format::{Message, SetValue, Value, value};
pub use user_api::system::registry_watch;
use user_api::system::{registry_create_key, registry_read_key, registry_set_value};

pub fn read_key(path: &str) -> Result<Key> {
    let mut bytes = Vec::new();
    loop {
        let size = registry_read_key(path, &mut bytes)?;
        if size <= bytes.len() {
            return Ok(Key::decode(&bytes[..size])?);
        }
        bytes
            .try_reserve(size - bytes.len())
            .map_err(|_| Error::NoMemory)?;
        bytes.resize(size, 0);
    }
}

pub fn create_key(path: &str, key: &Key) -> Result<()> {
    registry_create_key(path, &key.encode_to_vec())?;
    Ok(())
}

pub fn set_value(path: &str, name: &str, value: value::Value) -> Result<()> {
    let edit = SetValue {
        key_path: path.into(),
        name: name.into(),
        data: Some(Value { value: Some(value) }),
    };
    registry_set_value(&edit.encode_to_vec())?;
    Ok(())
}

pub fn delete_value(path: &str, name: &str) -> Result<()> {
    let edit = SetValue {
        key_path: path.into(),
        name: name.into(),
        data: None,
    };
    registry_set_value(&edit.encode_to_vec())?;
    Ok(())
}
