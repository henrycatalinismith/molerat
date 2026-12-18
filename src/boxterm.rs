//! Exposes a Molerat tree to the [Box](https://github.com/henrycatalinismith/box) terminal.
//!
//! Box runs apps inside zellij, so the app can't reach the macOS accessibility
//! API on its own: its window is Box's. Instead the app connects to a Unix
//! socket Box listens on, says which zellij pane it's in, and streams its
//! semantic tree as JSON lines. Box grafts the tree under that pane's
//! terminal node, so VoiceOver can read and act on it, and sends action
//! requests back over the same socket.
//!
//! Wire format, one JSON object per line:
//!
//! - app → Box: `{"hello": {"session", "pane", "name", "pid"}}` once, then
//!   `{"tree": {"focus", "nodes": [...]}}` for every publication.
//! - Box → app: `{"action": {"node", "action"}}`.

use accesskit::{Action, ActionRequest, Live, NodeId, Role, Toggled, TreeId, TreeUpdate};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{
        Arc, Mutex, PoisonError,
        mpsc::{self, Receiver},
    },
};

/// The environment variable Box sets to its socket's path.
const SOCKET_ENV: &str = "BOX_A11Y_SOCK";

/// Actions forwarded to Box when a node supports them.
const ACTIONS: [Action; 6] = [
    Action::Click,
    Action::Focus,
    Action::Expand,
    Action::Collapse,
    Action::Increment,
    Action::Decrement,
];

/// A wake-up callback, run when an action arrives.
type Waker = Arc<Mutex<Option<Box<dyn Fn() + Send>>>>;

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Outgoing<'a> {
    Hello {
        session: &'a str,
        pane: u64,
        name: &'a str,
        pid: u32,
    },
    Tree {
        focus: u64,
        nodes: Vec<WireNode<'a>>,
    },
}

#[derive(Serialize)]
struct WireNode<'a> {
    id: u64,
    role: Role,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    children: Vec<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    actions: Vec<Action>,
    #[serde(skip_serializing_if = "Option::is_none")]
    selected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expanded: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    toggled: Option<Toggled>,
    #[serde(skip_serializing_if = "Option::is_none")]
    live: Option<Live>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    disabled: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    hidden: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    numeric_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_numeric_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_numeric_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    position_in_set: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size_of_set: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    row_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    column_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    row_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    column_index: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Incoming {
    Action { node: u64, action: Action },
}

/// A connection to Box's accessibility socket.
pub(crate) struct BoxTerm {
    /// The socket, or `None` once Box has gone away.
    stream: Option<UnixStream>,
    /// Action requests read by the socket thread.
    actions: Receiver<ActionRequest>,
    /// Called when an action arrives, so the app can wake its event loop.
    waker: Waker,
}

impl fmt::Debug for BoxTerm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoxTerm")
            .field("connected", &self.stream.is_some())
            .finish_non_exhaustive()
    }
}

impl BoxTerm {
    /// Connects to Box, if the app is running in a zellij pane inside Box.
    pub(crate) fn connect(name: &str) -> Option<Self> {
        let session = std::env::var("ZELLIJ_SESSION_NAME").ok()?;
        let pane = std::env::var("ZELLIJ_PANE_ID").ok()?.parse().ok()?;
        let path = socket_path()?;
        let mut stream = UnixStream::connect(path).ok()?;
        let hello = Outgoing::Hello {
            session: &session,
            pane,
            name,
            pid: std::process::id(),
        };
        write_line(&mut stream, &hello).ok()?;

        let (sender, actions) = mpsc::channel();
        let waker: Waker = Arc::new(Mutex::new(None));
        let reader = stream.try_clone().ok()?;
        let thread_waker = Arc::clone(&waker);
        std::thread::Builder::new()
            .name("molerat-box".into())
            .spawn(move || {
                for line in BufReader::new(reader).lines() {
                    let Ok(line) = line else { break };
                    let Ok(Incoming::Action { node, action }) = serde_json::from_str(&line) else {
                        continue;
                    };
                    let request = ActionRequest {
                        action,
                        target_tree: TreeId::ROOT,
                        target_node: NodeId(node),
                        data: None,
                    };
                    if sender.send(request).is_err() {
                        break;
                    }
                    if let Some(wake) = &*thread_waker.lock().unwrap_or_else(PoisonError::into_inner)
                    {
                        wake();
                    }
                }
            })
            .ok()?;

        Some(Self {
            stream: Some(stream),
            actions,
            waker,
        })
    }

    /// Sends a full tree to Box.
    pub(crate) fn update(&mut self, update: &TreeUpdate) {
        let Some(stream) = &mut self.stream else {
            return;
        };
        let nodes = update
            .nodes
            .iter()
            .map(|(id, node)| WireNode {
                id: id.0,
                role: node.role(),
                label: node.label(),
                value: node.value(),
                description: node.description(),
                children: node.children().iter().map(|c| c.0).collect(),
                actions: ACTIONS
                    .into_iter()
                    .filter(|a| node.supports_action(*a))
                    .collect(),
                selected: node.is_selected(),
                expanded: node.is_expanded(),
                toggled: node.toggled(),
                live: node.live(),
                disabled: node.is_disabled(),
                hidden: node.is_hidden(),
                numeric_value: node.numeric_value(),
                min_numeric_value: node.min_numeric_value(),
                max_numeric_value: node.max_numeric_value(),
                position_in_set: node.position_in_set(),
                size_of_set: node.size_of_set(),
                row_count: node.row_count(),
                column_count: node.column_count(),
                row_index: node.row_index(),
                column_index: node.column_index(),
            })
            .collect();
        let tree = Outgoing::Tree {
            focus: update.focus.0,
            nodes,
        };
        if write_line(stream, &tree).is_err() {
            self.stream = None;
        }
    }

    /// Drains action requests sent by Box.
    pub(crate) fn drain_actions(&self) -> Vec<ActionRequest> {
        self.actions.try_iter().collect()
    }

    /// Sets the callback run when an action arrives.
    pub(crate) fn set_waker(&self, wake: Box<dyn Fn() + Send>) {
        *self.waker.lock().unwrap_or_else(PoisonError::into_inner) = Some(wake);
    }
}

/// Box's socket: from the environment, or its usual place when the app
/// runs in a zellij server Box didn't start.
fn socket_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(SOCKET_ENV) {
        return Some(path.into());
    }
    let home = std::env::var_os("HOME")?;
    let path = PathBuf::from(home).join("Library/Application Support/box/a11y.sock");
    path.exists().then_some(path)
}

fn write_line(stream: &mut UnixStream, message: &Outgoing<'_>) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    stream.write_all(&line)
}
