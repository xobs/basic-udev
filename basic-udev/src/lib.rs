use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    io::{BufRead, BufReader},
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
    sync::OnceLock,
};

pub struct Enumerator {
    subsystem: HashSet<PathBuf>,
}

const UDEV_ROOT: &str = "/sys";
const DEV_ROOT: &str = "/dev";

impl Enumerator {
    pub fn new() -> std::io::Result<Enumerator> {
        Ok(Enumerator {
            subsystem: HashSet::new(),
        })
    }

    pub fn match_subsystem(&mut self, subsystem: &str) -> std::io::Result<()> {
        self.subsystem.insert(subsystem.into());
        Ok(())
    }

    pub fn scan_devices(&mut self) -> std::io::Result<Box<dyn Iterator<Item = Device>>> {
        let mut devices = vec![];
        let device_path = PathBuf::from(UDEV_ROOT).join("class");
        let mut subsystems = self.subsystem.clone();

        // If there is no subsystem specified, it seems that we have to investigate
        // all subsystems.
        if subsystems.is_empty() {
            for subsystem in device_path.read_dir()? {
                subsystems.insert(subsystem?.path().to_owned());
            }
        }
        for subsystem in &subsystems {
            let device_path = device_path.join(subsystem);
            for dir_entry in device_path.read_dir()? {
                let Ok(dir_entry) = dir_entry else {
                    continue;
                };

                if let Ok(device) = Device::from_syspath(&dir_entry.path()) {
                    devices.push(device);
                }
            }
        }
        Ok(Box::new(devices.into_iter()))
    }
}

#[derive(Debug)]
#[allow(dead_code)]
pub struct Device {
    system_path: PathBuf,
    subsystem: Option<String>,
    driver: Option<String>,
    devnode: Option<PathBuf>,
    /// The attribute files below `system_path`. Each one is read when its value is first needed,
    /// because reading an attribute can have side effects in the driver.
    attributes: HashMap<String, OnceLock<Option<OsString>>>,
    properties: HashMap<String, OsString>,
    parent: Option<Box<Device>>,
}

impl Device {
    pub fn from_syspath(path: &Path) -> std::io::Result<Device> {
        let path = path.canonicalize()?;
        let mut parent = None;

        // Keep looking for a parent object.
        let mut parent_path = path.parent();
        loop {
            let Some(path) = parent_path else {
                break;
            };
            let uevent = path.join("uevent");
            if uevent.exists() && uevent.is_file() {
                parent = Self::from_syspath(path).ok().map(|parent| Box::new(parent));
                break;
            }
            parent_path = path.parent();
        }

        let uevent = path.join("uevent");
        if !uevent.exists() || !uevent.is_file() {
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        }

        let mut properties = HashMap::new();
        let uevent = std::fs::File::open(uevent)?;
        for line in BufReader::new(uevent).lines() {
            let Ok(line) = line else {
                break;
            };
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            properties.insert(
                key.to_owned(),
                OsString::from_vec(value.as_bytes().to_vec()),
            );
        }

        let subsystem = path.join("subsystem").canonicalize().ok().and_then(|dir| {
            dir.file_name()
                .and_then(|v| v.to_str())
                .map(|name| name.to_string())
        });
        let driver = path.join("driver").canonicalize().ok().and_then(|dir| {
            dir.file_name()
                .and_then(|v| v.to_str())
                .map(|name| name.to_string())
        });

        let mut attrs = HashMap::new();
        Self::update_attrs(&path, &path, &mut attrs);

        // TODO: What if /dev isn't where things are mounted?
        let mut devnode = None;
        if let Some(devname) = properties.get("DEVNAME") {
            let mut tmp_dev = Path::new(DEV_ROOT).to_path_buf();
            tmp_dev.push(devname);
            devnode = Some(tmp_dev)
        }

        Ok(Device {
            system_path: path.to_owned(),
            subsystem,
            driver,
            attributes: attrs,
            parent,
            properties,
            devnode,
        })
    }

    fn update_attrs(
        path: &Path,
        base: &Path,
        attrs: &mut HashMap<String, OnceLock<Option<OsString>>>,
    ) {
        let Ok(read_dir) = path.read_dir() else {
            return;
        };
        for entry in read_dir {
            let Ok(entry) = entry else {
                continue;
            };
            let entry_path = entry.path();
            if entry_path.is_symlink() {
                continue;
            }
            let entry_name = entry_path.file_name().and_then(|v| v.to_str());
            if entry_name == Some("uevent") || entry_name == Some("dev") {
                continue;
            }

            if entry_path.is_dir() {
                let mut sub_dir = entry_path.clone();
                sub_dir.push("uevent");
                if !sub_dir.exists() {
                    Self::update_attrs(&entry_path, base, attrs);
                    continue;
                }
            }

            if entry_path.is_file() {
                let Some(name) = entry_path
                    .strip_prefix(base)
                    .ok()
                    .map(|name| name.as_os_str())
                    .map(|name| name.to_str())
                    .flatten()
                    .map(|v| v.to_owned())
                else {
                    continue;
                };
                attrs.insert(name, OnceLock::new());
                continue;
            }
        }
    }

    pub fn parent_with_subsystem(
        &self,
        parent_subsystem: &str,
    ) -> std::io::Result<Option<&Device>> {
        let mut parent = &self.parent;
        loop {
            let Some(unwrapped_parent) = parent else {
                return Ok(None);
            };

            if unwrapped_parent.subsystem.as_deref() == Some(parent_subsystem) {
                return Ok(Some(&unwrapped_parent));
            }

            parent = &unwrapped_parent.parent;
        }
    }

    pub fn parent_with_subsystem_devtype(
        &self,
        parent_subsystem: &str,
        devtype: &str,
    ) -> std::io::Result<Option<&Device>> {
        let mut parent = &self.parent;
        loop {
            let Some(unwrapped_parent) = parent else {
                return Ok(None);
            };

            if unwrapped_parent.subsystem.as_deref() == Some(parent_subsystem)
                && unwrapped_parent
                    .property_value("DEVTYPE")
                    .map(|x| x.to_str())
                    .flatten()
                    == Some(devtype)
            {
                return Ok(Some(&unwrapped_parent));
            }
            parent = &unwrapped_parent.parent;
        }
    }

    pub fn property_value(&self, key: &str) -> Option<&OsStr> {
        self.properties.get(key).map(|x| x.as_os_str())
    }

    pub fn attribute_value(&self, key: &str) -> Option<&OsStr> {
        self.attributes
            .get(key)?
            .get_or_init(|| read_attribute(&self.system_path.join(key)))
            .as_deref()
    }

    pub fn devnode(&self) -> Option<&Path> {
        self.devnode.as_deref()
    }

    pub fn syspath(&self) -> &Path {
        self.system_path.as_path()
    }
}

fn read_attribute(path: &Path) -> Option<OsString> {
    let mut value = std::fs::read(path).ok()?;
    // String values seem to have an additional newline. Remove that.
    if value.last() == Some(&b'\n') {
        value.pop();
    }
    Some(OsString::from_vec(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attributes_are_read_on_first_use() {
        let dir = std::env::temp_dir().join(format!("basic-udev-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("uevent"), "").unwrap();
        std::fs::write(dir.join("product"), "early\n").unwrap();

        let device = Device::from_syspath(&dir).unwrap();

        std::fs::write(dir.join("product"), "first use\n").unwrap();
        assert_eq!(device.attribute_value("product").unwrap(), "first use");

        std::fs::write(dir.join("product"), "too late\n").unwrap();
        assert_eq!(device.attribute_value("product").unwrap(), "first use");
        assert_eq!(device.attribute_value("missing"), None);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
