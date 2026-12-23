//! An SFTP server in memory, for tests that need what a real one would only
//! give to root: files that belong to other people. It knows everything by
//! its full path; the folders things are in are taken to be there.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use russh_sftp::client::SftpSession;
use russh_sftp::extensions::POSIX_RENAME;
use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, Packet, SftpHandle, Status,
    StatusCode, Version,
};

use super::RemoteFs;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    File(String),
    Link(String),
    Folder,
    /// Of a running program.
    Socket,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub kind: Kind,
    pub uid: u32,
    pub gid: u32,
    /// The low twelve bits.
    pub mode: u32,
    /// Counts up with every file made.
    pub made: u32,
}

impl Node {
    fn attributes(&self) -> FileAttributes {
        let (kind, size) = match &self.kind {
            Kind::File(text) => (0o100_000, text.len()),
            Kind::Link(to) => (0o120_000, to.len()),
            Kind::Folder => (0o040_000, 0),
            Kind::Socket => (0o140_000, 0),
        };
        FileAttributes {
            size: Some(size as u64),
            uid: Some(self.uid),
            gid: Some(self.gid),
            permissions: Some(kind | self.mode),
            atime: Some(self.made),
            mtime: Some(self.made),
            ..FileAttributes::default()
        }
    }
}

/// The server's disk, and who is logged in to it.
pub struct Disk {
    pub nodes: BTreeMap<String, Node>,
    pub uid: u32,
    /// The first is the group new files get.
    pub groups: Vec<u32>,
    /// Whether asking for a path's real name follows symlinks.
    pub resolves_links: bool,
    /// Whether the disk has no room for anything more.
    pub full: bool,
    /// Whether it has OpenSSH's own rename, which replaces a file.
    pub renames_over: bool,
    /// Whether the answer to its next such rename is lost on the way.
    pub loses_answer: bool,
    /// Whether the next such rename is lost before it is done.
    pub loses_request: bool,
    /// How many more changes get through before the connection is lost.
    pub changes_left: Option<u32>,
    /// The paths there were after every rename and removal.
    pub history: Vec<Vec<String>>,
    /// Folders opened for listing and not listed yet, by their handles.
    listing: BTreeMap<String, String>,
    made: u32,
}

/// Whose rename or removal comes next, for a test where several connections
/// work on the same files. Once there is no order left, anyone's does.
pub struct Turns {
    order: Mutex<VecDeque<usize>>,
    moved_on: tokio::sync::Notify,
}

impl Turns {
    pub fn new(order: impl IntoIterator<Item = usize>) -> Arc<Self> {
        Arc::new(Self {
            order: Mutex::new(order.into_iter().collect()),
            moved_on: tokio::sync::Notify::new(),
        })
    }

    /// `who` changes nothing more, so nobody waits for it.
    pub fn done(&self, who: usize) {
        self.order.lock().unwrap().retain(|next| *next != who);
        self.moved_on.notify_waiters();
    }

    async fn wait(&self, who: usize) {
        loop {
            let mut moved_on = std::pin::pin!(self.moved_on.notified());
            moved_on.as_mut().enable();
            if self.order.lock().unwrap().front().is_none_or(|n| *n == who) {
                return;
            }
            moved_on.await;
        }
    }

    fn over(&self) {
        self.order.lock().unwrap().pop_front();
        self.moved_on.notify_waiters();
    }
}

#[derive(Clone)]
pub struct FakeServer(pub Arc<Mutex<Disk>>, Option<(usize, Arc<Turns>)>);

impl FakeServer {
    pub fn new(uid: u32, groups: &[u32]) -> Self {
        let disk = Disk {
            nodes: BTreeMap::new(),
            uid,
            groups: groups.to_vec(),
            resolves_links: true,
            full: false,
            renames_over: false,
            loses_answer: false,
            loses_request: false,
            changes_left: None,
            history: Vec::new(),
            listing: BTreeMap::new(),
            made: 0,
        };
        Self(Arc::new(Mutex::new(disk)), None)
    }

    /// The same server, for the connection that is `who` in `turns`.
    pub fn taking_turns(&self, who: usize, turns: &Arc<Turns>) -> Self {
        Self(self.0.clone(), Some((who, turns.clone())))
    }

    /// Rename or remove something, when it is this connection's turn.
    async fn in_turn(
        &self,
        change: impl FnOnce(&mut Disk) -> Result<(), StatusCode>,
    ) -> Result<(), StatusCode> {
        if let Some((who, turns)) = &self.1 {
            turns.wait(*who).await;
        }
        let result = {
            let mut disk = self.0.lock().unwrap();
            let result = disk.change().and_then(|()| change(&mut disk));
            let paths = disk.nodes.keys().cloned().collect();
            disk.history.push(paths);
            result
        };
        if let Some((_, turns)) = &self.1 {
            turns.over();
        }
        result
    }

    pub fn file(&self, path: &str, text: &str, uid: u32, gid: u32, mode: u32) {
        let kind = Kind::File(text.into());
        let mut disk = self.0.lock().unwrap();
        let made = disk.next_made();
        let node = Node {
            kind,
            uid,
            gid,
            mode,
            made,
        };
        disk.nodes.insert(path.into(), node);
    }

    pub fn link(&self, path: &str, to: &str) {
        let node = Node {
            kind: Kind::Link(to.into()),
            uid: 0,
            gid: 0,
            mode: 0o777,
            made: 0,
        };
        self.0.lock().unwrap().nodes.insert(path.into(), node);
    }

    pub fn folder(&self, path: &str, uid: u32, gid: u32) {
        let node = Node {
            kind: Kind::Folder,
            uid,
            gid,
            mode: 0o755,
            made: 0,
        };
        self.0.lock().unwrap().nodes.insert(path.into(), node);
    }

    /// A file's text, owner, group and mode.
    pub fn at(&self, path: &str) -> (String, u32, u32, u32) {
        match self.0.lock().unwrap().nodes.get(path) {
            Some(Node {
                kind: Kind::File(text),
                uid,
                gid,
                mode,
                ..
            }) => (text.clone(), *uid, *gid, *mode),
            other => panic!("{path} is {other:?}"),
        }
    }

    pub fn paths(&self) -> Vec<String> {
        self.0.lock().unwrap().nodes.keys().cloned().collect()
    }

    pub async fn session(&self) -> SftpSession {
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        russh_sftp::server::run(theirs, self.clone()).await;
        SftpSession::new(ours).await.unwrap()
    }

    pub async fn connect(&self) -> RemoteFs {
        let sftp = self.session().await;
        RemoteFs { sftp }
    }
}

impl Disk {
    /// Where a path leads once its symlinks are followed.
    fn follow(&self, path: &str) -> String {
        let mut path = path.to_string();
        while let Some(Node {
            kind: Kind::Link(to),
            ..
        }) = self.nodes.get(&path)
        {
            path = to.clone();
        }
        path
    }

    fn next_made(&mut self) -> u32 {
        self.made += 1;
        self.made
    }

    /// Whether a change still gets through.
    fn change(&mut self) -> Result<(), StatusCode> {
        match &mut self.changes_left {
            Some(0) => Err(StatusCode::ConnectionLost),
            Some(left) => {
                *left -= 1;
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn node(&self, path: &str) -> Result<&Node, StatusCode> {
        self.nodes.get(path).ok_or(StatusCode::NoSuchFile)
    }

    fn rename(&mut self, from: &str, to: &str) -> Result<(), StatusCode> {
        let node = self.nodes.remove(from).ok_or(StatusCode::NoSuchFile)?;
        self.nodes.insert(to.into(), node);
        Ok(())
    }

    fn may_write(&self, node: &Node) -> bool {
        let bit = if self.uid == node.uid {
            0o200
        } else if self.groups.contains(&node.gid) {
            0o020
        } else {
            0o002
        };
        self.uid == 0 || node.mode & bit != 0
    }
}

/// The path a handle was opened with.
fn opened(handle: &SftpHandle) -> String {
    String::from_utf8(handle.as_bytes().to_vec()).unwrap()
}

fn ok(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: "Ok".into(),
        language_tag: "en-US".into(),
    }
}

/// Handles are the paths they were opened with, a folder's with a number.
impl russh_sftp::server::Handler for FakeServer {
    type Error = StatusCode;

    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, StatusCode> {
        let mut version = Version::new();
        if self.0.lock().unwrap().renames_over {
            version.extensions.insert(POSIX_RENAME.into(), "1".into());
        }
        Ok(version)
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        pflags: OpenFlags,
        attrs: FileAttributes,
    ) -> Result<Handle, StatusCode> {
        let mut disk = self.0.lock().unwrap();
        if pflags.contains(OpenFlags::WRITE) {
            disk.change()?;
        }
        if pflags.contains(OpenFlags::EXCLUDE) && disk.nodes.contains_key(&filename) {
            return Err(StatusCode::Failure);
        }
        let path = disk.follow(&filename);
        match disk.node(&path).cloned() {
            Ok(node) if pflags.contains(OpenFlags::WRITE) => {
                if !disk.may_write(&node) {
                    return Err(StatusCode::PermissionDenied);
                }
                if pflags.contains(OpenFlags::TRUNCATE) {
                    let kind = Kind::File(String::new());
                    disk.nodes.insert(path.clone(), Node { kind, ..node });
                }
            }
            Ok(_) => {}
            Err(e) if !pflags.contains(OpenFlags::CREATE) => return Err(e),
            Err(_) => {
                let node = Node {
                    kind: Kind::File(String::new()),
                    uid: disk.uid,
                    gid: disk.groups[0],
                    mode: attrs.permissions.unwrap_or(0o644) & 0o7777,
                    made: disk.next_made(),
                };
                disk.nodes.insert(path.clone(), node);
            }
        }
        Ok(Handle {
            id,
            handle: path.into(),
        })
    }

    async fn close(&mut self, id: u32, _handle: SftpHandle) -> Result<Status, StatusCode> {
        Ok(ok(id))
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, StatusCode> {
        let mut disk = self.0.lock().unwrap();
        disk.change()?;
        if disk.full {
            return Err(StatusCode::Failure);
        }
        let path = opened(&handle);
        let node = disk.nodes.get_mut(&path).ok_or(StatusCode::NoSuchFile)?;
        let Kind::File(text) = &mut node.kind else {
            return Err(StatusCode::Failure);
        };
        assert_eq!(offset, text.len() as u64, "written in order");
        text.push_str(std::str::from_utf8(&data).unwrap());
        Ok(ok(id))
    }

    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, StatusCode> {
        let (text, ..) = self.at(&opened(&handle));
        let rest = text.as_bytes().get(offset as usize..).unwrap_or(&[]);
        if rest.is_empty() {
            return Err(StatusCode::Eof);
        }
        let data = rest[..rest.len().min(len as usize)].to_vec();
        Ok(Data { id, data })
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, StatusCode> {
        let disk = self.0.lock().unwrap();
        let attrs = disk.node(&path)?.attributes();
        Ok(Attrs { id, attrs })
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, StatusCode> {
        let disk = self.0.lock().unwrap();
        let attrs = disk.node(&disk.follow(&path))?.attributes();
        Ok(Attrs { id, attrs })
    }

    async fn setstat(
        &mut self,
        id: u32,
        path: String,
        attrs: FileAttributes,
    ) -> Result<Status, StatusCode> {
        let mut disk = self.0.lock().unwrap();
        let path = disk.follow(&path);
        let mut node = disk.node(&path)?.clone();
        let root = disk.uid == 0;
        if !root && disk.uid != node.uid {
            return Err(StatusCode::PermissionDenied);
        }
        if let (Some(uid), Some(gid)) = (attrs.uid, attrs.gid) {
            if !root && (uid != node.uid || !disk.groups.contains(&gid)) {
                return Err(StatusCode::PermissionDenied);
            }
            (node.uid, node.gid) = (uid, gid);
            node.mode &= 0o1777;
        }
        if let Some(mode) = attrs.permissions {
            node.mode = mode & 0o7777;
        }
        disk.nodes.insert(path, node);
        Ok(ok(id))
    }

    async fn remove(&mut self, id: u32, filename: String) -> Result<Status, StatusCode> {
        self.in_turn(|disk| {
            if disk.node(&filename)?.kind == Kind::Folder {
                return Err(StatusCode::Failure);
            }
            disk.nodes.remove(&filename);
            Ok(())
        })
        .await?;
        Ok(ok(id))
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: String,
        newpath: String,
    ) -> Result<Status, StatusCode> {
        self.in_turn(|disk| {
            if disk.nodes.contains_key(&newpath) {
                return Err(StatusCode::Failure);
            }
            disk.rename(&oldpath, &newpath)
        })
        .await?;
        Ok(ok(id))
    }

    /// Only the rename that replaces what has the new name.
    async fn extended(
        &mut self,
        id: u32,
        request: String,
        data: Vec<u8>,
    ) -> Result<Packet, StatusCode> {
        if request != POSIX_RENAME || !self.0.lock().unwrap().renames_over {
            return Err(StatusCode::OpUnsupported);
        }
        // An answer that says nothing, rather than none that takes long.
        let nothing = Handle {
            id,
            handle: String::new().into(),
        };
        if std::mem::take(&mut self.0.lock().unwrap().loses_request) {
            return Ok(nothing.into());
        }
        // Two names, each after its length in four bytes.
        let data = String::from_utf8(data).unwrap();
        let (len, rest) = data.split_at(4);
        let len = u32::from_be_bytes(len.as_bytes().try_into().unwrap());
        let (from, rest) = rest.split_at(len as usize);
        self.in_turn(|disk| disk.rename(from, &rest[4..])).await?;
        if std::mem::take(&mut self.0.lock().unwrap().loses_answer) {
            return Ok(nothing.into());
        }
        Ok(ok(id).into())
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, StatusCode> {
        let mut disk = self.0.lock().unwrap();
        disk.node(&path)?;
        let handle = format!("{path} {}", disk.next_made());
        disk.listing.insert(handle.clone(), path);
        Ok(Handle {
            id,
            handle: handle.into(),
        })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, StatusCode> {
        let mut disk = self.0.lock().unwrap();
        let path = disk
            .listing
            .remove(&opened(&handle))
            .ok_or(StatusCode::Eof)?;
        let inside = format!("{path}/");
        let files = disk
            .nodes
            .iter()
            .filter_map(|(path, node)| {
                let name = path.strip_prefix(&inside)?;
                (!name.contains('/')).then(|| File::new(name, node.attributes()))
            })
            .collect();
        Ok(Name { id, files })
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, StatusCode> {
        let disk = self.0.lock().unwrap();
        let real = if disk.resolves_links {
            disk.follow(&path)
        } else {
            path
        };
        Ok(Name {
            id,
            files: vec![File::dummy(real)],
        })
    }
}
