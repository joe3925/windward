use crate::registry::read_key;
use crate::service::Result;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::cmp::Reverse;
use registry_format::{Key, value::Value};

pub const WINDOW_MANAGER: &str = "Desktop/WindowManager";
pub const ALLOW_MANAGER_CHANGE: &str = "Desktop/AllowWindowManagerChange";
pub const ALLOW_LAUNCH: &str = "Applications/AllowLaunch";
pub const ALLOW_ELEVATION: &str = "Applications/AllowElevation";
pub const ALLOW_DRIVER_INSTALL: &str = "Devices/AllowDriverInstallation";
pub const ALLOW_SERVICE_INSTALL: &str = "Services/AllowInstallation";

pub struct Policy {
    root: Key,
}

pub struct EffectivePolicy<'a> {
    scopes: Vec<&'a Key>,
}

impl Policy {
    pub fn load() -> Result<Self> {
        Ok(Self {
            root: read_key("POLICY")?,
        })
    }

    pub fn for_user(&self, user: u64, memberships: &[u64]) -> Result<EffectivePolicy<'_>> {
        let mut scopes = Vec::new();
        if let Some(machine) = self.root.sub_keys.get("Machine") {
            scopes.push(machine);
        }
        if let Some(users) = self.root.sub_keys.get("Users")
            && let Some(key) = users.sub_keys.get(&user.to_string())
        {
            scopes.push(key);
        }
        if let Some(groups) = self.root.sub_keys.get("Groups") {
            let mut applicable = Vec::new();
            for &id in memberships {
                if let Some(group) = groups.sub_keys.get(&id.to_string()) {
                    let priority = match group.values.get("Priority") {
                        None => 0,
                        Some(_) => group
                            .number("Priority")
                            .ok_or("Invalid group policy priority")?,
                    };
                    applicable.push((Reverse(priority), id, group));
                }
            }
            applicable.sort_unstable_by_key(|&(rank, id, _)| (rank, id));
            scopes.extend(applicable.into_iter().map(|(_, _, key)| key));
        }
        Ok(EffectivePolicy { scopes })
    }
}

impl EffectivePolicy<'_> {
    pub fn get(&self, path: &str) -> Result<Option<&Value>> {
        if path
            .split(['/', '\\'])
            .any(|name| matches!(name, "" | "." | "..") || name.contains('\0'))
        {
            return Err("Invalid policy path".into());
        }
        let mut components = path.rsplit(['/', '\\']);
        let name = components.next().ok_or("Missing policy name")?;
        for &scope in &self.scopes {
            if let Some(key) = components
                .clone()
                .rev()
                .try_fold(scope, |key, name| key.sub_keys.get(name))
                && let Some(value) = key.values.get(name)
            {
                return Ok(Some(value.value.as_ref().ok_or("Missing policy value")?));
            }
        }
        Ok(None)
    }

    pub fn allows(&self, path: &str) -> Result<bool> {
        match self.get(path)? {
            Some(Value::Bool(allowed)) => Ok(*allowed),
            None => Ok(true),
            _ => Err("Expected a boolean policy".into()),
        }
    }

    pub fn string(&self, path: &str) -> Result<Option<&str>> {
        match self.get(path)? {
            Some(Value::Str(value)) => Ok(Some(value)),
            None => Ok(None),
            _ => Err("Expected a string policy".into()),
        }
    }

    pub fn allows_manager_change(&self) -> Result<bool> {
        Ok(self.string(WINDOW_MANAGER)?.is_none() && self.allows(ALLOW_MANAGER_CHANGE)?)
    }
}
