use crate::{
    dto::{Failure, valid_name},
    files::Files,
    hub::Hub,
};
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::Semaphore,
    time::timeout,
};

pub(crate) const MAX_REQUEST: usize = 4096;
const MAX_STATE: usize = 64 * 1024;
const MAX_TABS: usize = 32;
const MAX_TITLE: usize = 128;
const MAX_REV: u64 = (1 << 53) - 1;
const LOCAL_DEADLINE: Duration = Duration::from_secs(5);
const SOCKET: &str = "ui-tabs.sock";
const STATE_FILE: &str = "ui-tabs.json";
const NEXT_STATE: &str = ".ui-tabs-next";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Tab {
    id: String,
    opened_by: String,
    title: String,
    target: String,
    opened_at_ms: i64,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Tabs {
    tabs: Vec<Tab>,
    active_tab_id: Option<String>,
    rev: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
pub enum Action {
    Open {
        target: String,
        title: Option<String>,
        #[serde(default = "focus_by_default")]
        focus: bool,
        actor: Option<String>,
    },
    Focus {
        id: String,
        actor: Option<String>,
    },
    Close {
        id: String,
        actor: Option<String>,
    },
}

fn focus_by_default() -> bool {
    true
}

fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_title(title: &str) -> bool {
    title.len() <= MAX_TITLE && !title.trim().is_empty() && !title.chars().any(char::is_control)
}

fn default_title(target: &str) -> Result<&str, Failure> {
    match target {
        "post" => Ok("Post"),
        "timeline" => Ok("Timeline"),
        "files" => Ok("Files"),
        _ => match target.split_once(':') {
            Some(("stream", name)) if valid_name(name) => Ok(name),
            Some(("file", location)) => {
                Files::validate_location(location)?;
                let title = location.rsplit('/').next().unwrap();
                Ok(&title[..title.floor_char_boundary(MAX_TITLE.min(title.len()))])
            }
            _ => Err(Failure::new(400, "invalid tab target")),
        },
    }
}

impl Tabs {
    fn valid(&self) -> bool {
        let mut ids = HashSet::new();
        let mut targets = HashSet::new();
        self.rev <= MAX_REV
            && self.tabs.len() <= MAX_TABS
            && self.tabs.iter().all(|t| {
                valid_id(&t.id)
                    && ids.insert(&t.id)
                    && targets.insert(&t.target)
                    && valid_name(&t.opened_by)
                    && valid_title(&t.title)
                    && default_title(&t.target).is_ok()
                    && (0..=MAX_REV as i64).contains(&t.opened_at_ms)
            })
            && self
                .active_tab_id
                .as_ref()
                .is_none_or(|id| ids.contains(id))
    }

    fn change(&mut self, action: Action) -> Result<bool, Failure> {
        match action {
            Action::Open {
                target,
                title,
                focus,
                actor,
            } => {
                let default = default_title(&target)?;
                let title = title.as_deref().unwrap_or(default);
                let actor = actor.unwrap_or_else(|| "owner".into());
                if !valid_title(title) || !valid_name(&actor) {
                    return Err(Failure::new(400, "invalid tab title or actor"));
                }
                if let Some(tab) = self.tabs.iter().find(|tab| tab.target == target) {
                    return Ok(focus && select(&mut self.active_tab_id, &tab.id));
                }
                if self.tabs.len() == MAX_TABS {
                    return Err(Failure::new(409, "tab capacity reached"));
                }
                let title = title.to_owned();
                let id = format!("{:032x}", rand::rng().random::<u128>());
                if focus {
                    select(&mut self.active_tab_id, &id);
                }
                self.tabs.push(Tab {
                    id,
                    title,
                    target,
                    opened_by: actor,
                    opened_at_ms: chrono::Utc::now().timestamp_millis(),
                });
                Ok(true)
            }
            Action::Focus { id, .. } | Action::Close { id, .. } if !valid_id(&id) => {
                Err(Failure::new(400, "invalid tab ID"))
            }
            Action::Focus { actor, .. } | Action::Close { actor, .. }
                if actor.as_deref().is_some_and(|name| !valid_name(name)) =>
            {
                Err(Failure::new(400, "invalid tab actor"))
            }
            Action::Focus { id, .. } => {
                if self.tabs.iter().any(|tab| tab.id == id) {
                    Ok(select(&mut self.active_tab_id, &id))
                } else {
                    Err(Failure::new(404, "tab not found"))
                }
            }
            Action::Close { id, .. } => {
                let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else {
                    return Ok(false);
                };
                self.tabs.remove(index);
                if self.active_tab_id.as_ref() == Some(&id) {
                    self.active_tab_id = self.tabs.last().map(|tab| tab.id.clone());
                }
                Ok(true)
            }
        }
    }
}

fn select(active: &mut Option<String>, id: &str) -> bool {
    if active.as_deref() == Some(id) {
        return false;
    }
    *active = Some(id.into());
    true
}

pub(crate) struct Cut {
    pub tabs: Tabs,
    pub seq: u64,
}

pub(crate) struct Registry {
    root: PathBuf,
    _lock: File,
    state: Mutex<Tabs>,
    pub hub: Arc<Hub>,
    pub files: Files,
    pub work: Arc<Semaphore>,
}

fn invalid_state() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid private tab state")
}

fn access_failure(error: io::Error) -> Failure {
    eprintln!("ui tab persistence: {error}");
    Failure::new(500, "tab state could not be saved")
}

fn own_uid() -> u32 {
    // SAFETY: geteuid has no arguments or memory preconditions.
    unsafe { libc::geteuid() }
}

fn private_file(file: &File) -> io::Result<()> {
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != own_uid() || meta.mode() & 0o077 != 0 {
        return Err(invalid_state());
    }
    Ok(())
}

impl Registry {
    pub fn open(root: &Path, hub: Arc<Hub>, files: Files) -> io::Result<Self> {
        let metadata = fs::symlink_metadata(root)?;
        if fs::canonicalize(root)? != root
            || !metadata.is_dir()
            || metadata.uid() != own_uid()
            || metadata.mode() & 0o077 != 0
        {
            return Err(io::Error::other(
                "ui_tabs_dir must be a private directory owned by crew ui",
            ));
        }
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(root.join("ui-tabs.lock"))?;
        private_file(&lock)?;
        lock.try_lock()?;

        let state = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(root.join(STATE_FILE))
        {
            Ok(file) => {
                private_file(&file)?;
                let mut data = Vec::new();
                file.take((MAX_STATE + 1) as u64).read_to_end(&mut data)?;
                if data.len() > MAX_STATE {
                    return Err(invalid_state());
                }
                let stored: Tabs = serde_json::from_slice(&data).map_err(|_| invalid_state())?;
                if !stored.valid() {
                    return Err(invalid_state());
                }
                stored
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Tabs::default(),
            Err(error) => return Err(error),
        };
        // A killed writer can leave one disposable staging file. The committed file wins.
        match fs::remove_file(root.join(NEXT_STATE)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(Self {
            root: root.to_owned(),
            _lock: lock,
            state: Mutex::new(state),
            hub,
            files,
            work: Arc::new(Semaphore::new(4)),
        })
    }

    pub fn get(&self) -> Cut {
        let state = self.state.lock().unwrap();
        self.cut(&state)
    }

    fn cut(&self, state: &Tabs) -> Cut {
        Cut {
            tabs: state.clone(),
            seq: self.hub.seq(),
        }
    }

    pub fn act(&self, action: Action) -> Result<Cut, Failure> {
        if let Action::Open { target, .. } = &action
            && let Some(location) = target.strip_prefix("file:")
        {
            self.files.validate_target(location)?;
        }
        let mut state = self.state.lock().unwrap();
        let mut next = state.clone();
        if next.change(action)? {
            next.rev = next
                .rev
                .checked_add(1)
                .filter(|rev| *rev <= MAX_REV)
                .ok_or_else(|| Failure::new(409, "tab revision limit reached"))?;
            let directory = self.replace_state(&next).map_err(access_failure)?;
            let synced = directory.sync_all();
            *state = next;
            // This update is already externally visible after rename, even if directory sync fails.
            self.hub
                .publish("ui_tabs", "replace", "ui_tabs", serde_json::json!(*state));
            synced.map_err(access_failure)?;
        }
        Ok(self.cut(&state))
    }

    fn replace_state(&self, next: &Tabs) -> io::Result<File> {
        let directory = File::open(&self.root)?;
        let temporary = self.root.join(NEXT_STATE);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        let result = (|| {
            serde_json::to_writer(&mut file, next)?;
            file.sync_all()?;
            fs::rename(&temporary, self.root.join(STATE_FILE))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result.map(|_| directory)
    }

    pub fn listen(&self) -> io::Result<UnixListener> {
        let path = self.root.join(SOCKET);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_socket() && meta.uid() == own_uid() => {
                fs::remove_file(&path)?;
            }
            Ok(_) => return Err(invalid_state()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(listener)
    }

    pub async fn serve_local(self: Arc<Self>, listener: UnixListener) -> io::Result<()> {
        let connections = Arc::new(Semaphore::new(8));
        loop {
            let (socket, _) = listener.accept().await?;
            if !same_user(&socket) {
                continue;
            }
            let Ok(permit) = connections.clone().try_acquire_owned() else {
                continue;
            };
            let registry = self.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let _ = timeout(LOCAL_DEADLINE, receive(registry, socket)).await;
            });
        }
    }
}

fn same_user(socket: &UnixStream) -> bool {
    socket
        .peer_cred()
        .is_ok_and(|credential| credential.uid() == own_uid())
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum LocalReply {
    State(Tabs),
    Error { status: u16, error: String },
}

async fn receive(registry: Arc<Registry>, mut socket: UnixStream) -> io::Result<()> {
    let mut data = Vec::new();
    BufReader::new((&mut socket).take((MAX_REQUEST + 1) as u64))
        .read_until(b'\n', &mut data)
        .await?;
    if data.len() > MAX_REQUEST || data.last() != Some(&b'\n') {
        return Err(io::Error::other("invalid tab request"));
    }
    let request = serde_json::from_slice::<Option<Action>>(&data)?;
    let permit = registry
        .work
        .clone()
        .try_acquire_owned()
        .map_err(io::Error::other)?;
    let reply = match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        request.map_or_else(|| Ok(registry.get()), |action| registry.act(action))
    })
    .await
    .map_err(io::Error::other)?
    {
        Ok(cut) => LocalReply::State(cut.tabs),
        Err(failure) => LocalReply::Error {
            status: failure.status,
            error: failure.message,
        },
    };
    socket.write_all(&serde_json::to_vec(&reply)?).await?;
    socket.shutdown().await
}

pub async fn request_local(
    root: &Path,
    action: Option<Action>,
) -> Result<serde_json::Value, String> {
    timeout(LOCAL_DEADLINE, async {
        let mut socket = UnixStream::connect(root.join(SOCKET))
            .await
            .map_err(|error| format!("cannot connect to crew ui at {}: {error}", root.display()))?;
        if !same_user(&socket) {
            return Err("crew ui socket has an unexpected owner".into());
        }
        let mut request = serde_json::to_vec(&action).map_err(|error| error.to_string())?;
        request.push(b'\n');
        if request.len() > MAX_REQUEST {
            return Err("tab request too large".into());
        }
        socket
            .write_all(&request)
            .await
            .map_err(|error| error.to_string())?;
        let mut response = Vec::new();
        socket
            .take((MAX_STATE + 1) as u64)
            .read_to_end(&mut response)
            .await
            .map_err(|error| error.to_string())?;
        if response.len() > MAX_STATE {
            return Err("tab response too large".into());
        }
        match serde_json::from_slice::<LocalReply>(&response).map_err(|error| error.to_string())? {
            LocalReply::State(tabs) => {
                serde_json::to_value(tabs).map_err(|error| error.to_string())
            }
            LocalReply::Error { status, error } => Err(format!("{error} ({status})")),
        }
    })
    .await
    .map_err(|_| "crew ui tab request timed out".to_owned())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        dto::View,
        files::tests::Tree,
        hub::{Message, Want},
    };

    fn open(target: &str, focus: bool) -> Action {
        Action::Open {
            target: target.into(),
            title: None,
            focus,
            actor: Some("fixture".into()),
        }
    }

    #[tokio::test]
    async fn durable_idempotency_capacity_and_fenced_restart() {
        let tree = Tree::new();
        let hub = Arc::new(Hub::new());
        let wanted = [Want {
            view: View::from_key("ui_tabs").unwrap(),
            after: 0,
        }];
        let queue = hub.subscribe(&wanted, &hub.generation);
        let registry = Registry::open(&tree.0, hub.clone(), tree.files()).unwrap();
        let first = registry.act(open("post", false)).unwrap();
        let id = first.tabs.tabs[0].id.clone();
        assert_eq!(first.tabs.rev, 1);
        assert!(first.tabs.active_tab_id.is_none());
        assert_eq!(first.tabs.tabs[0].opened_by, "fixture");
        assert!(
            matches!(queue.next().await, Some(Message::Patch(patch, views))
            if patch.seq == first.seq && patch.value["rev"] == 1 && views == ["ui_tabs"])
        );

        let repeat = registry
            .act(Action::Open {
                target: "post".into(),
                title: Some("replacement".into()),
                focus: false,
                actor: Some("someone-else".into()),
            })
            .unwrap();
        assert_eq!(repeat.seq, first.seq);
        assert_eq!(repeat.tabs.tabs[0].title, "Post");
        assert_eq!(repeat.tabs.tabs[0].id, id);
        assert_eq!(
            repeat.tabs.tabs[0].opened_at_ms,
            first.tabs.tabs[0].opened_at_ms
        );
        let focus = registry
            .act(Action::Focus {
                id: id.clone(),
                actor: None,
            })
            .unwrap();
        assert_eq!(focus.tabs.active_tab_id.as_deref(), Some(id.as_str()));
        assert_eq!(
            registry
                .act(Action::Focus {
                    id: id.clone(),
                    actor: None
                })
                .unwrap()
                .seq,
            focus.seq
        );

        for n in 1..MAX_TABS {
            registry
                .act(open(&format!("stream:fixture-{n}"), false))
                .unwrap();
        }
        assert_eq!(
            registry.act(open("timeline", true)).err().unwrap().status,
            409
        );
        assert_eq!(
            registry.act(open("post", true)).unwrap().tabs.rev,
            MAX_TABS as u64 + 1
        );
        assert!(Registry::open(&tree.0, Arc::new(Hub::new()), tree.files()).is_err());
        drop(registry);

        fs::write(tree.0.join(NEXT_STATE), b"partial generated write").unwrap();
        let recovered = Registry::open(&tree.0, Arc::new(Hub::new()), tree.files()).unwrap();
        assert!(!tree.0.join(NEXT_STATE).exists());
        assert_eq!(
            recovered.get().tabs.active_tab_id.as_deref(),
            Some(id.as_str())
        );
        assert_eq!(recovered.get().tabs.rev, MAX_TABS as u64 + 1);
        let closed = recovered
            .act(Action::Close {
                id: id.clone(),
                actor: None,
            })
            .unwrap();
        assert_eq!(
            closed.tabs.active_tab_id,
            closed.tabs.tabs.last().map(|tab| tab.id.clone())
        );
        assert_eq!(
            recovered
                .act(Action::Close {
                    id: id.clone(),
                    actor: None
                })
                .unwrap()
                .seq,
            closed.seq
        );
        assert_eq!(
            recovered
                .act(Action::Focus { id, actor: None })
                .err()
                .unwrap()
                .status,
            404
        );
    }
}
