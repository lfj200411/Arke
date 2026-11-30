//! A fake phone for tests (#292): devices and their files in memory, behind the same
//! [`Portable`] trait the WPD backend implements, so everything above it is tested without a
//! phone.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::time::SystemTime;

use parking_lot::Mutex;

use crate::error::{RemoteError, RemoteResult};
use crate::hub::TransferSink;
use crate::mtp::{Device, Object, ObjectId, Portable, object_location, segments};

/// A file or folder on a fake device.
#[derive(Clone, Debug)]
pub struct Node {
    id: u64,
    data: Data,
}

#[derive(Clone, Debug)]
enum Data {
    File(Vec<u8>),
    Folder(BTreeMap<String, Node>),
}

impl Node {
    fn new(data: Data) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            data,
        }
    }

    /// A folder holding `items`.
    pub fn folder<const N: usize>(items: [(&str, Self); N]) -> Self {
        Self::new(Data::Folder(
            items.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
        ))
    }

    /// A file holding `bytes`.
    pub fn file(bytes: &[u8]) -> Self {
        Self::new(Data::File(bytes.to_vec()))
    }

    fn at(&self, path: &str) -> Option<&Self> {
        let mut node = self;
        for name in segments(path) {
            match &node.data {
                Data::Folder(items) => node = items.get(name)?,
                Data::File(_) => return None,
            }
        }
        Some(node)
    }

    fn folder_mut(&mut self, path: &str) -> RemoteResult<&mut BTreeMap<String, Self>> {
        let mut node = self;
        for name in segments(path) {
            let Data::Folder(items) = &mut node.data else {
                return Err(RemoteError::NotFound);
            };
            node = items.get_mut(name).ok_or(RemoteError::NotFound)?;
        }
        match &mut node.data {
            Data::Folder(items) => Ok(items),
            Data::File(_) => Err(RemoteError::NotFound),
        }
    }

    fn object(name: &str, node: &Self) -> Object {
        Object {
            id: ObjectId {
                session: 0,
                value: node.id.to_string(),
            },
            name: name.to_owned(),
            is_folder: matches!(node.data, Data::Folder(_)),
            size: match &node.data {
                Data::File(bytes) => bytes.len() as u64,
                Data::Folder(_) => 0,
            },
            modified: Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)),
        }
    }
}

/// Fake devices: plug them in and out, lock their screens.
#[derive(Default)]
pub struct FakeDevices {
    devices: Mutex<Vec<(Device, Node, bool)>>,
}

impl FakeDevices {
    /// Connects a device named `name` with key `key` holding `root` (its storages).
    pub fn plug(&self, key: &str, name: &str, root: Node) {
        self.devices.lock().push((
            Device {
                key: key.to_owned(),
                name: name.to_owned(),
            },
            root,
            false,
        ));
    }

    /// Disconnects the device `key`.
    pub fn unplug(&self, key: &str) {
        self.devices.lock().retain(|(d, _, _)| d.key != key);
    }

    /// Locks or unlocks the device's screen (locked devices refuse access).
    pub fn set_locked(&self, key: &str, locked: bool) {
        for (d, _, l) in self.devices.lock().iter_mut() {
            if d.key == key {
                *l = locked;
            }
        }
    }

    fn with<T>(&self, key: &str, f: impl FnOnce(&Node) -> RemoteResult<T>) -> RemoteResult<T> {
        let (root, locked) = self
            .devices
            .lock()
            .iter()
            .find(|(d, _, _)| d.key == key)
            .map(|(_, root, locked)| (root.clone(), *locked))
            .ok_or(RemoteError::DeviceGone)?;
        if locked {
            return Err(RemoteError::Locked);
        }
        f(&root)
    }

    fn with_mut<T>(
        &self,
        key: &str,
        f: impl FnOnce(&mut Node) -> RemoteResult<T>,
    ) -> RemoteResult<T> {
        let mut devices = self.devices.lock();
        let (_, root, locked) = devices
            .iter_mut()
            .find(|(device, _, _)| device.key == key)
            .ok_or(RemoteError::DeviceGone)?;
        if *locked {
            return Err(RemoteError::Locked);
        }
        let result = f(root);
        drop(devices);
        result
    }

    fn read_file(
        &self,
        device: &str,
        path: &str,
        expected: Option<&Object>,
        out: &mut dyn Write,
        max: u64,
        sink: &dyn TransferSink,
    ) -> RemoteResult<u64> {
        let bytes = self.with(device, |root| {
            let node = root.at(path).ok_or(RemoteError::NotFound)?;
            if expected.is_some_and(|o| !o.matches(&Node::object(&o.name, node))) {
                return Err(RemoteError::SourceChanged);
            }
            match &node.data {
                Data::File(bytes) => Ok(bytes.clone()),
                Data::Folder(_) => Err(RemoteError::Server("not a file".into())),
            }
        })?;
        let n = bytes.len().min(usize::try_from(max).unwrap_or(usize::MAX));
        for chunk in bytes[..n].chunks(4) {
            if sink.cancelled() {
                return Err(RemoteError::Cancelled);
            }
            out.write_all(chunk)?;
            sink.add_bytes(chunk.len() as u64);
        }
        Ok(n as u64)
    }

    fn create(&self, device: &str, path: &str, node: Node) -> RemoteResult<()> {
        let (parent, name) = object_location(path)?;
        self.with_mut(device, |root| {
            let items = root.folder_mut(parent)?;
            free_name(items, name, None)?;
            items.insert(name.to_owned(), node);
            Ok(())
        })
    }
}

fn free_name(items: &BTreeMap<String, Node>, name: &str, except: Option<&str>) -> RemoteResult<()> {
    let name = name.to_lowercase();
    if items
        .keys()
        .any(|key| Some(key.as_str()) != except && key.to_lowercase() == name)
    {
        return Err(RemoteError::Exists);
    }
    Ok(())
}

impl Portable for FakeDevices {
    fn devices(&self) -> RemoteResult<Vec<Device>> {
        Ok(self
            .devices
            .lock()
            .iter()
            .map(|(d, _, _)| d.clone())
            .collect())
    }

    fn list(&self, device: &str, path: &str) -> RemoteResult<Vec<Object>> {
        self.with(device, |root| match root.at(path).map(|n| &n.data) {
            Some(Data::Folder(items)) => {
                Ok(items.iter().map(|(k, v)| Node::object(k, v)).collect())
            }
            Some(Data::File(_)) => Err(RemoteError::Server("not a folder".into())),
            None => Err(RemoteError::NotFound),
        })
    }

    fn stat(&self, device: &str, path: &str) -> RemoteResult<Object> {
        self.with(device, |root| {
            let node = root.at(path).ok_or(RemoteError::NotFound)?;
            let name = segments(path).last().copied().unwrap_or_default();
            Ok(Node::object(name, node))
        })
    }

    fn read(
        &self,
        device: &str,
        path: &str,
        out: &mut dyn Write,
        max: u64,
        sink: &dyn TransferSink,
    ) -> RemoteResult<u64> {
        self.read_file(device, path, None, out, max, sink)
    }

    fn read_object(
        &self,
        device: &str,
        path: &str,
        object: &Object,
        out: &mut dyn Write,
        sink: &dyn TransferSink,
    ) -> RemoteResult<u64> {
        self.read_file(device, path, Some(object), out, u64::MAX, sink)
    }

    fn remove_copied(&self, device: &str, path: &str, object: &Object) -> RemoteResult<()> {
        let (parent, name) = object_location(path)?;
        self.with_mut(device, |root| {
            let items = root.folder_mut(parent)?;
            let node = items.get(name).ok_or(RemoteError::NotFound)?;
            if !object.matches(&Node::object(name, node))
                || matches!(&node.data, Data::Folder(children) if !children.is_empty())
            {
                return Err(RemoteError::SourceChanged);
            }
            items.remove(name);
            Ok(())
        })
    }

    fn mkdir(&self, device: &str, path: &str) -> RemoteResult<()> {
        self.create(device, path, Node::folder([]))
    }

    fn upload(
        &self,
        device: &str,
        path: &str,
        reader: &mut dyn Read,
        mut len: u64,
        sink: &dyn TransferSink,
    ) -> RemoteResult<()> {
        let (parent, name) = object_location(path)?;
        self.with_mut(device, |root| {
            free_name(root.folder_mut(parent)?, name, None)
        })?;
        let mut bytes = Vec::new();
        while len > 0 && !sink.cancelled() {
            let mut chunk = [0; 4];
            let n = len.min(4);
            let chunk = &mut chunk[..n as usize];
            reader.read_exact(chunk)?;
            bytes.extend_from_slice(chunk);
            sink.add_bytes(n);
            len -= n;
        }
        if sink.cancelled() {
            return Err(RemoteError::Cancelled);
        }
        self.create(device, path, Node::new(Data::File(bytes)))
    }

    fn rename(&self, device: &str, from: &str, to: &str) -> RemoteResult<()> {
        let (parent, name) = object_location(from)?;
        let (to_parent, new_name) = object_location(to)?;
        if parent != to_parent {
            return Err(io::Error::from(io::ErrorKind::Unsupported).into());
        }
        self.with_mut(device, |root| {
            let items = root.folder_mut(parent)?;
            free_name(items, new_name, Some(name))?;
            let item = items.remove(name).ok_or(RemoteError::NotFound)?;
            items.insert(new_name.to_owned(), item);
            Ok(())
        })
    }

    fn delete(&self, device: &str, path: &str, sink: &dyn TransferSink) -> RemoteResult<()> {
        if sink.cancelled() {
            return Err(RemoteError::Cancelled);
        }
        let (parent, name) = object_location(path)?;
        self.with_mut(device, |root| {
            root.folder_mut(parent)?
                .remove(name)
                .ok_or(RemoteError::NotFound)?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use arke_core::fs::Fs as _;
    use arke_core::remote::RemoteUrl;

    use super::*;
    use crate::hub::{NoProgress, Remotes, RemotesConfig};

    struct NoHttp;

    impl crate::dav::Transport for NoHttp {
        fn send(
            &self,
            _: crate::dav::Request<'_>,
            _: &mut dyn Write,
            _: crate::dav::Progress<'_>,
        ) -> RemoteResult<u16> {
            Err(RemoteError::Server("no http".into()))
        }
    }

    fn phone() -> (Arc<FakeDevices>, Arc<Remotes>) {
        let devices = Arc::new(FakeDevices::default());
        devices.plug(
            "pixel-7-3fa2c1",
            "Pixel 7",
            Node::folder([(
                "Internal shared storage",
                Node::folder([(
                    "DCIM",
                    Node::folder([("IMG_0001.jpg", Node::file(b"jpeg bytes"))]),
                )]),
            )]),
        );
        let remotes = Remotes::new(RemotesConfig {
            known_hosts: None,
            cache_dir: std::env::temp_dir().join(format!("arke-mtp-test-{}", std::process::id())),
            secrets: Arc::new(crate::creds::NoSecrets),
            transport: Arc::new(NoHttp),
            portable: Arc::clone(&devices) as Arc<dyn Portable>,
        });
        (devices, remotes)
    }

    fn url(s: &str) -> RemoteUrl {
        RemoteUrl::from_path(Path::new(s)).unwrap()
    }

    /// Browsing and copying off the phone go through the same calls as any remote location.
    #[test]
    fn a_phone_is_browsed_and_read_like_a_remote_folder() {
        let (_, remotes) = phone();
        assert_eq!(remotes.portable_devices().unwrap()[0].name, "Pixel 7");
        let fs = crate::RoutingFs::new(Arc::new(arke_core::RealFs), Arc::clone(&remotes));
        let root: Vec<String> = fs
            .read_dir(Path::new("mtp://pixel-7-3fa2c1"))
            .unwrap()
            .map(|e| e.unwrap().name.to_string())
            .collect();
        assert_eq!(root, ["Internal shared storage"]);
        let photo = url("mtp://pixel-7-3fa2c1/Internal shared storage/DCIM/IMG_0001.jpg");
        let entry = remotes.stat(&photo).unwrap();
        assert_eq!((entry.size, entry.is_dir_like()), (10, false));
        assert_eq!(remotes.read_head(&photo, 4).unwrap(), b"jpeg");
        let tmp_dir = tempfile::tempdir().unwrap();
        let dest = tmp_dir.path().join("copy.jpg");
        remotes.download_file(&photo, &dest, &NoProgress).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"jpeg bytes");
    }

    /// A listing keeps only names of items in the folder; ones that would be a path, or empty,
    /// are left out.
    #[test]
    fn a_listing_leaves_out_names_that_are_not_names() {
        let devices = Arc::new(FakeDevices::default());
        devices.plug(
            "odd",
            "Odd",
            Node::folder([(
                "Storage",
                Node::folder([
                    ("ok.txt", Node::file(b"x")),
                    ("..", Node::file(b"x")),
                    ("", Node::file(b"x")),
                    ("a/b", Node::file(b"x")),
                    (r"..\..\c", Node::file(b"x")),
                    ("d\0e", Node::file(b"x")),
                ]),
            )]),
        );
        let remotes = Remotes::new(RemotesConfig {
            known_hosts: None,
            cache_dir: std::env::temp_dir().join(format!("arke-mtp-odd-{}", std::process::id())),
            secrets: Arc::new(crate::creds::NoSecrets),
            transport: Arc::new(NoHttp),
            portable: Arc::clone(&devices) as Arc<dyn Portable>,
        });
        let storage = url("mtp://odd/Storage");
        let names: Vec<String> = remotes
            .list(&storage)
            .unwrap()
            .iter()
            .map(|e| e.name.to_string())
            .collect();
        assert_eq!(names, ["ok.txt"]);
        let transfers = remotes.transfer_children(&storage).unwrap();
        assert_eq!(transfers.len(), 1);
        assert_eq!(transfers[0].phone.as_ref().unwrap().name, "ok.txt");
    }

    #[test]
    fn phone_writes_preserve_existing_files_and_storage_roots() {
        let (_, remotes) = phone();
        let dcim = url("mtp://pixel-7-3fa2c1/Internal shared storage/DCIM");
        let photo = dcim.join("IMG_0001.jpg");
        let folder = dcim.join("new");
        let file = folder.join("test.bin");
        let renamed = folder.join("renamed.bin");
        let empty = folder.join("empty.txt");

        remotes.mkdir(&folder).unwrap();
        remotes
            .upload_file(
                Path::new("test.bin"),
                &file,
                &mut &b"contents"[..],
                8,
                &NoProgress,
            )
            .unwrap();
        remotes.create_empty(&empty).unwrap();
        assert!(matches!(
            remotes.rename(&file, &empty),
            Err(RemoteError::Exists)
        ));
        assert!(matches!(
            remotes.create_empty(&file),
            Err(RemoteError::Exists)
        ));
        remotes.rename(&file, &renamed).unwrap();
        assert_eq!(remotes.read(&renamed, 8).unwrap(), b"contents");
        assert!(matches!(remotes.stat(&file), Err(RemoteError::NotFound)));
        assert!(matches!(
            remotes.delete(&dcim.parent().unwrap(), &NoProgress),
            Err(RemoteError::ReadOnly)
        ));
        remotes.delete(&folder, &NoProgress).unwrap();
        assert!(matches!(remotes.stat(&folder), Err(RemoteError::NotFound)));
        assert_eq!(remotes.read(&photo, 10).unwrap(), b"jpeg bytes");
    }

    /// A locked phone and a pulled cable say what happened.
    #[test]
    fn a_locked_or_unplugged_phone_says_so() {
        let (devices, remotes) = phone();
        let root = url("mtp://pixel-7-3fa2c1");
        devices.set_locked("pixel-7-3fa2c1", true);
        assert!(matches!(remotes.list(&root), Err(RemoteError::Locked)));
        devices.set_locked("pixel-7-3fa2c1", false);
        assert!(remotes.list(&root).is_ok());
        devices.unplug("pixel-7-3fa2c1");
        assert!(matches!(remotes.list(&root), Err(RemoteError::DeviceGone)));
        assert!(remotes.portable_devices().unwrap().is_empty());
    }
}
