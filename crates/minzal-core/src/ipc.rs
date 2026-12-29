//! How the browser link and the command line talk to the running app: one JSON
//! object per line, over a pipe that only the signed-in user can open.

use crate::manager::{Event, Manager};
use crate::model::{Id, NewDownload, Status};
use crate::settings::Capture;
use crate::{APP_ID, Error, Result};
use interprocess::local_socket::tokio::{Stream, prelude::*};
use interprocess::local_socket::{ListenerOptions, Name};
use serde::{Deserialize, Serialize};
use std::path::Path;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const MAX_MESSAGE: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Ping,
    /// Adds downloads. With `confirm` the window asks first, if the user wants
    /// to be asked.
    Add {
        items: Vec<NewDownload>,
        #[serde(default)]
        confirm: bool,
    },
    /// What the browser extension should take over.
    CaptureRules,
    List,
    Start { ids: Vec<Id> },
    Pause { ids: Vec<Id> },
    PauseAll,
    ResumeAll,
    Remove {
        ids: Vec<Id>,
        #[serde(default)]
        delete_files: bool,
    },
    Show,
    Quit,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Response {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ids: Vec<Id>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture: Option<Capture>,
    /// "en" or "ar" as the app shows it, for the extension.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Of the app, so that the extension notices an update.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub list: Vec<Row>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Row {
    pub id: Id,
    pub title: String,
    pub status: Status,
    pub done: u64,
    pub size: Option<u64>,
    pub bytes_per_sec: u64,
    pub error: Option<String>,
}

/// Carries out a request.
pub async fn handle(m: &Manager, request: Request) -> Response {
    let mut out = Response { ok: true, ..Default::default() };
    let result = match request {
        Request::Ping => Ok(()),
        Request::Add { items, confirm } => {
            if confirm && m.settings().confirm && m.has_listener() {
                m.send(Event::Confirm(items));
                Ok(())
            } else {
                let added = items.iter().try_for_each(|n| m.add(n).map(|id| out.ids.push(id)));
                if confirm {
                    m.send(Event::Started(out.ids.clone()));
                }
                added
            }
        }
        Request::CaptureRules => {
            let s = m.settings();
            out.language = Some(if s.language.is_arabic() { "ar" } else { "en" }.into());
            out.capture = Some(s.capture);
            out.version = Some(env!("CARGO_PKG_VERSION").into());
            Ok(())
        }
        Request::List => {
            out.list = m
                .list()
                .into_iter()
                .map(|v| Row {
                    id: v.download.id,
                    title: v.download.title(),
                    status: v.download.status,
                    done: v.done(),
                    size: v.size(),
                    bytes_per_sec: v.speed() as u64,
                    error: v.download.error.clone().or_else(|| v.live.as_ref().and_then(|l| l.problem.clone())),
                })
                .collect();
            Ok(())
        }
        Request::Start { ids } => m.start(&ids),
        Request::Pause { ids } => m.pause(&ids),
        Request::PauseAll => m.pause_all(),
        Request::ResumeAll => m.resume_all(),
        Request::Remove { ids, delete_files } => m.remove(&ids, delete_files).await,
        Request::Show => {
            m.send(Event::ShowWindow);
            Ok(())
        }
        Request::Quit => {
            m.send(Event::Quit);
            Ok(())
        }
    };
    if let Err(e) = result {
        out.ok = false;
        out.error = Some(e.to_string());
    }
    out
}

fn socket_name(app: &str, data_dir: &Path) -> std::io::Result<Name<'static>> {
    #[cfg(windows)]
    {
        use interprocess::local_socket::{GenericNamespaced, ToNsName};
        // The folder is inside the user's profile, so every user has their own.
        let id = crate::short_hash(&data_dir.to_string_lossy().to_lowercase());
        format!("{app}-{id}").to_ns_name::<GenericNamespaced>()
    }
    #[cfg(not(windows))]
    {
        use interprocess::local_socket::{GenericFilePath, ToFsName};
        data_dir.join(format!("{app}.sock")).to_fs_name::<GenericFilePath>()
    }
}

/// Listens until the app ends. Fails if another instance is already listening.
pub fn serve(manager: Manager, data_dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let listener = ListenerOptions::new()
        .name(socket_name(APP_ID, data_dir)?)
        // Clears a socket left behind by a crash. Callers check for a living
        // instance first.
        .try_overwrite(true)
        .create_tokio()?;
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok(s) => drop(tokio::spawn(talk(manager.clone(), s))),
                Err(e) => {
                    tracing::warn!("could not accept a connection: {e}");
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
        }
    });
    Ok(())
}

async fn talk(m: Manager, stream: Stream) -> std::io::Result<()> {
    let mut reader = BufReader::new(&stream);
    let mut writer = &stream;
    loop {
        let mut line = Vec::new();
        if (&mut reader).take(MAX_MESSAGE).read_until(b'\n', &mut line).await? == 0 {
            return Ok(());
        }
        let response = match serde_json::from_slice(&line) {
            Ok(r) => handle(&m, r).await,
            Err(e) => Response { error: Some(format!("not understood: {e}")), ..Default::default() },
        };
        let mut text = serde_json::to_vec(&response)?;
        text.push(b'\n');
        writer.write_all(&text).await?;
        writer.flush().await?;
    }
}

/// A connection to the running app.
pub struct Client(BufReader<Stream>);

impl Client {
    /// Fails if the app is not running.
    pub async fn connect(data_dir: &Path) -> std::io::Result<Self> {
        Self::connect_as(APP_ID, data_dir).await
    }

    pub(crate) async fn connect_as(app: &str, data_dir: &Path) -> std::io::Result<Self> {
        Ok(Self(BufReader::new(Stream::connect(socket_name(app, data_dir)?).await?)))
    }

    pub async fn call(&mut self, request: &Request) -> Result<Response> {
        let mut text = serde_json::to_vec(request)?;
        text.push(b'\n');
        self.0.write_all(&text).await?;
        self.0.flush().await?;
        let mut line = Vec::new();
        if (&mut self.0).take(MAX_MESSAGE).read_until(b'\n', &mut line).await? == 0 {
            return Err(Error::Other("The app closed the connection".into()));
        }
        Ok(serde_json::from_slice(&line)?)
    }
}
