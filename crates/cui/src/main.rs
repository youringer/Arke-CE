#![allow(
    clippy::bool_to_int_with_if,
    clippy::cast_possible_wrap,
    clippy::collapsible_if,
    clippy::map_unwrap_or,
    clippy::match_same_arms,
    clippy::missing_const_for_fn,
    clippy::redundant_closure_for_method_calls,
    clippy::too_many_lines,
    clippy::unnecessary_sort_by,
    clippy::unnested_or_patterns,
    clippy::unused_self,
    reason = "the CUI keeps a compact event loop and terminal layout helpers"
)]

//! Arke CUI: a yazi-style terminal file manager with Arke's local and WebDAV locations.
//!
//! Keys: j/k or arrows move, Enter opens, h/Backspace goes up, Tab switches pane,
//! / filters, s sorts, r reloads, m marks, d deletes, a makes a folder, R renames,
//! c/x/p copy/cut/paste, u uploads the marked local file, i signs in, o opens with
//! the system default app, ? shows help, q quits.

#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
use std::{
    collections::HashSet,
    io::stdout,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, anyhow};
use arke_core::{
    entry::{Entry, EntryKind},
    remote::RemoteUrl,
};
use arke_remote::{
    NoProgress, RemoteResult, Remotes, RemotesConfig, creds::CredentialManager, http::WinHttp,
    wpd::Wpd,
};
use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, Paragraph},
};

#[derive(Clone, Debug)]
enum Location {
    Local(PathBuf),
    Remote(String),
}

impl Location {
    fn is_remote(&self) -> bool {
        matches!(self, Self::Remote(_))
    }

    fn label(&self) -> String {
        match self {
            Self::Local(p) => p.to_string_lossy().into_owned(),
            Self::Remote(u) => u.clone(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sort {
    Name,
    Size,
    Date,
}

impl Sort {
    fn next(self) -> Self {
        match self {
            Self::Name => Self::Size,
            Self::Size => Self::Date,
            Self::Date => Self::Name,
        }
    }
}

struct Pane {
    location: Location,
    entries: Vec<Entry>,
    selected: usize,
    offset: usize,
    sort: Sort,
    filter: String,
}

impl Pane {
    fn new(location: Location) -> Self {
        Self {
            location,
            entries: Vec::new(),
            selected: 0,
            offset: 0,
            sort: Sort::Name,
            filter: String::new(),
        }
    }

    fn selected_entry(&self) -> Option<&Entry> {
        self.entries.get(self.selected)
    }

    fn move_by(&mut self, delta: isize) {
        let len = self.entries.len();
        if len == 0 {
            return;
        }
        self.selected = if delta < 0 {
            self.selected.saturating_sub((-delta) as usize)
        } else {
            (self.selected + delta as usize).min(len - 1)
        };
    }

    fn clamp_scroll(&mut self, height: usize) {
        let last = self.entries.len().saturating_sub(1);
        if self.selected > last {
            self.selected = last;
        }
        if self.selected < self.offset {
            self.offset = self.selected;
        }
        if height > 0 && self.selected >= self.offset + height {
            self.offset = self.selected + 1 - height;
        }
    }
}

#[derive(Clone)]
enum Clipboard {
    Empty,
    Copy(Location, Vec<String>),
    Cut(Location, Vec<String>),
}

enum Prompt {
    None,
    Filter,
    Mkdir,
    Rename,
    SignIn,
    Delete,
}

struct App {
    panes: [Pane; 2],
    focus: usize,
    remotes: Arc<Remotes>,
    marks: HashSet<String>,
    clipboard: Clipboard,
    prompt: Prompt,
    input: String,
    message: String,
    show_help: bool,
    quit: bool,
}

struct Upload(Vec<u8>, usize);

impl std::io::Read for Upload {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let n = self.1.min(out.len());
        out[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
        self.1 += n;
        Ok(n)
    }
}

impl std::io::Seek for Upload {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        let len = self.0.len() as i64;
        let next = match pos {
            std::io::SeekFrom::Start(n) => n as i64,
            std::io::SeekFrom::End(n) => len + n,
            std::io::SeekFrom::Current(n) => self.1 as i64 + n,
        };
        if next < 0 || next > len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "bad seek",
            ));
        }
        self.1 = next as usize;
        Ok(next as u64)
    }
}

fn main() -> Result<()> {
    let (remotes, places) = build_remotes()?;
    let local = Pane::new(Location::Local(std::env::current_dir()?));
    let remote = Pane::new(Location::Remote(
        places
            .first()
            .cloned()
            .unwrap_or_else(|| "webdav://".into()),
    ));
    let mut app = App {
        panes: [local, remote],
        focus: 0,
        remotes,
        marks: HashSet::new(),
        clipboard: Clipboard::Empty,
        prompt: Prompt::None,
        input: String::new(),
        message: "ready".into(),
        show_help: false,
        quit: false,
    };
    app.reload(0);
    app.reload(1);

    enable_raw_mode()?;
    let mut out = stdout();
    execute!(out, EnterAlternateScreen, EnableMouseCapture)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(out))?;
    let result = run(&mut terminal, &mut app);
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    result
}

fn run(terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>, app: &mut App) -> Result<()> {
    while !app.quit {
        terminal.draw(|f| draw(f, app))?;
        let Ok(Event::Key(key)) = event::read() else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        app.handle_key(key.code);
    }
    Ok(())
}

fn build_remotes() -> Result<(Arc<Remotes>, Vec<String>)> {
    let appdata = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_default();
    let settings_path = appdata.join("Arke").join("settings.json");
    let settings: serde_json::Value = match std::fs::read(&settings_path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => serde_json::Value::Null,
    };
    let mut places = Vec::new();
    if let Some(list) = settings.get("remote_places").and_then(|v| v.as_array()) {
        for item in list {
            if let Some(url) = item.get("url").and_then(|v| v.as_str()) {
                places.push(url.to_owned());
            }
        }
    }
    let cache_dir = std::env::temp_dir().join("Arke").join("remote");
    let _ = std::fs::create_dir_all(&cache_dir);
    let transport = Arc::new(WinHttp::new().context("WinHTTP unavailable")?);
    let remotes = Remotes::new(RemotesConfig {
        known_hosts: std::env::var_os("APPDATA")
            .map(|dir| PathBuf::from(dir).join("Arke").join("known_hosts")),
        cache_dir,
        secrets: Arc::new(CredentialManager),
        transport,
        portable: Arc::new(Wpd::new()),
    });
    remotes.set_allow_http_all(
        settings
            .get("allow_http_dav")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    );
    remotes.set_allow_untrusted_cert(
        settings
            .get("allow_untrusted_cert")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    );
    Ok((remotes, places))
}

impl App {
    fn pane(&self) -> &Pane {
        &self.panes[self.focus]
    }

    fn pane_mut(&mut self) -> &mut Pane {
        &mut self.panes[self.focus]
    }

    fn remote_url(&self, text: &str) -> Option<RemoteUrl> {
        RemoteUrl::parse_input(text)
    }

    fn reload(&mut self, index: usize) {
        let location = self.panes[index].location.clone();
        let result = match &location {
            Location::Local(path) => local_list(path),
            Location::Remote(text) => {
                let Some(url) = self.remote_url(text) else {
                    self.panes[index].entries.clear();
                    self.message = "invalid remote URL".into();
                    return;
                };
                r(self.remotes.resolve_dav(&url))
                    .and_then(|resolved| r(self.remotes.list(&resolved)))
            }
        };
        match result {
            Ok(mut entries) => {
                let pane = &mut self.panes[index];
                match pane.sort {
                    Sort::Name => entries.sort_by(|a, b| a.name.cmp(&b.name)),
                    Sort::Size => entries.sort_by(|a, b| b.size.cmp(&a.size)),
                    Sort::Date => entries.sort_by(|a, b| b.modified.cmp(&a.modified)),
                }
                pane.entries = entries;
                pane.clamp_scroll(20);
                self.message = format!("{} — {} items", location.label(), pane.entries.len());
            }
            Err(err) => {
                self.panes[index].entries.clear();
                self.message = format!("list failed: {err}");
            }
        }
    }

    fn enter(&mut self) {
        let pane = self.pane();
        let Some(entry) = pane.selected_entry().cloned() else {
            return;
        };
        let location = pane.location.clone();
        match location {
            Location::Local(path) => {
                let next = path.join(entry.name.as_ref());
                if entry.kind == EntryKind::Dir
                    || matches!(entry.kind, EntryKind::Link { is_dir: true })
                {
                    self.panes[self.focus].location = Location::Local(next);
                    self.panes[self.focus].selected = 0;
                    self.panes[self.focus].offset = 0;
                    self.reload(self.focus);
                } else {
                    self.open_path(&next);
                }
            }
            Location::Remote(text) => {
                let Some(url) = self.remote_url(&text) else {
                    return;
                };
                let child = url.join(&entry.name);
                if entry.kind == EntryKind::Dir
                    || matches!(entry.kind, EntryKind::Link { is_dir: true })
                {
                    self.panes[self.focus].location = Location::Remote(child.to_string());
                    self.panes[self.focus].selected = 0;
                    self.panes[self.focus].offset = 0;
                    self.reload(self.focus);
                } else {
                    self.open_remote(&child, &entry.name);
                }
            }
        }
    }

    fn parent(&mut self) {
        let pane = self.pane();
        let next = match &pane.location {
            Location::Local(path) => path.parent().map(|p| Location::Local(p.to_path_buf())),
            Location::Remote(text) => self.remote_url(text).map(|u| {
                let mut parts: Vec<&str> = u.path.split('/').filter(|p| !p.is_empty()).collect();
                parts.pop();
                Location::Remote(format!(
                    "{}{}",
                    u.origin(),
                    if parts.is_empty() {
                        String::new()
                    } else {
                        format!("/{}", parts.join("/"))
                    }
                ))
            }),
        };
        if let Some(next) = next {
            self.panes[self.focus].location = next;
            self.panes[self.focus].selected = 0;
            self.panes[self.focus].offset = 0;
            self.reload(self.focus);
        }
    }

    fn open_path(&mut self, path: &Path) {
        match shell_open(&path.to_string_lossy()) {
            Ok(()) => self.message = format!("opened {}", path.display()),
            Err(err) => self.message = format!("open failed: {err}"),
        }
    }

    fn open_remote(&mut self, url: &RemoteUrl, name: &str) {
        let dest = self.remotes.cache_dir().join(name);
        match self.remotes.download_file(url, &dest, &NoProgress) {
            Ok(()) => self.open_path(&dest),
            Err(err) => self.message = format!("download failed: {err}"),
        }
    }

    fn selected_names(&self) -> Vec<String> {
        let pane = self.pane();
        if self.marks.is_empty() {
            pane.selected_entry()
                .map(|e| e.name.to_string())
                .into_iter()
                .collect()
        } else {
            pane.entries
                .iter()
                .filter(|e| self.marks.contains(e.name.as_ref()))
                .map(|e| e.name.to_string())
                .collect()
        }
    }

    fn delete_selected(&mut self) {
        let names = self.selected_names();
        let location = self.pane().location.clone();
        let mut failed = Vec::new();
        for name in names {
            let result = match &location {
                Location::Local(dir) => {
                    let path = dir.join(&name);
                    if path.is_dir() {
                        std::fs::remove_dir_all(&path).map_err(|e| anyhow!("{e}"))
                    } else {
                        std::fs::remove_file(&path).map_err(|e| anyhow!("{e}"))
                    }
                }
                Location::Remote(text) => self
                    .remote_url(text)
                    .map(|u| r(self.remotes.delete(&u.join(&name), &NoProgress)))
                    .unwrap_or_else(|| Err(anyhow!("bad URL"))),
            };
            if let Err(err) = result {
                failed.push(format!("{name}: {err}"));
            }
        }
        self.marks.clear();
        self.message = if failed.is_empty() {
            "deleted".into()
        } else {
            format!("delete failed: {}", failed.join("; "))
        };
        self.reload(self.focus);
    }

    fn make_dir(&mut self) {
        let name = self.input.trim();
        if name.is_empty() {
            return;
        }
        let location = self.pane().location.clone();
        let result = match location {
            Location::Local(dir) => std::fs::create_dir(dir.join(name)).map_err(|e| anyhow!("{e}")),
            Location::Remote(text) => self
                .remote_url(&text)
                .map(|u| {
                    let child = u.join(name);
                    r(self.remotes.mkdir(&child))
                })
                .unwrap_or_else(|| Err(anyhow!("bad URL"))),
        };
        self.message = match result {
            Ok(()) => format!("created {name}"),
            Err(err) => format!("mkdir failed: {err}"),
        };
        self.reload(self.focus);
    }

    fn rename_selected(&mut self) {
        let Some(old) = self.pane().selected_entry().map(|e| e.name.to_string()) else {
            return;
        };
        let new = self.input.trim();
        if new.is_empty() || new == old {
            return;
        }
        let location = self.pane().location.clone();
        let result = match location {
            Location::Local(dir) => {
                std::fs::rename(dir.join(&old), dir.join(new)).map_err(|e| e.into())
            }
            Location::Remote(text) => self
                .remote_url(&text)
                .map(|u| r(self.remotes.rename(&u.join(&old), &u.join(new))))
                .unwrap_or_else(|| Err(anyhow!("bad URL"))),
        };
        self.message = match result {
            Ok(()) => format!("renamed {old} -> {new}"),
            Err(err) => format!("rename failed: {err}"),
        };
        self.reload(self.focus);
    }

    fn copy_or_cut(&mut self, cut: bool) {
        let names = self.selected_names();
        if names.is_empty() {
            return;
        }
        self.clipboard = if cut {
            Clipboard::Cut(self.pane().location.clone(), names)
        } else {
            Clipboard::Copy(self.pane().location.clone(), names)
        };
        self.message = format!(
            "{} {} item(s)",
            if cut { "cut" } else { "copied" },
            self.selected_names().len()
        );
    }

    fn paste(&mut self) {
        let clipboard = self.clipboard.clone();
        let target = self.pane().location.clone();
        let (from, names, cut) = match clipboard {
            Clipboard::Empty => return,
            Clipboard::Copy(from, names) => (from, names, false),
            Clipboard::Cut(from, names) => (from, names, true),
        };
        let mut failed = Vec::new();
        for name in names {
            let result = match (&from, &target) {
                (Location::Local(src), Location::Local(dst)) => {
                    let from = src.join(&name);
                    let to = dst.join(&name);
                    let done = if from.is_dir() {
                        copy_dir(&from, &to)
                    } else {
                        std::fs::copy(&from, &to).map(|_| ())
                    }
                    .map_err(|e| anyhow!("{e}"));
                    if done.is_ok() && cut {
                        let removed = if from.is_dir() {
                            std::fs::remove_dir_all(&from)
                        } else {
                            std::fs::remove_file(&from)
                        };
                        removed.map_err(|e| anyhow!("{e}"))
                    } else {
                        done
                    }
                }
                (Location::Local(src), Location::Remote(text)) => {
                    let Ok(path) = std::fs::read(src.join(&name)) else {
                        continue;
                    };
                    self.remote_url(text)
                        .map(|u| {
                            let mut body = Upload(path.clone(), 0);
                            r(self.remotes.upload_file(
                                &src.join(&name),
                                &u.join(&name),
                                &mut body,
                                path.len() as u64,
                                &NoProgress,
                            ))
                        })
                        .unwrap_or_else(|| Err(anyhow!("bad URL")))
                }
                (Location::Remote(text), Location::Local(dst)) => self
                    .remote_url(text)
                    .map(|u| {
                        r(self
                            .remotes
                            .download_file(&u.join(&name), &dst.join(&name), &NoProgress))
                    })
                    .unwrap_or_else(|| Err(anyhow!("bad URL"))),
                (Location::Remote(_), Location::Remote(_)) => {
                    Err(anyhow!("remote-to-remote copy is not supported"))
                }
            };
            if let Err(err) = result {
                failed.push(format!("{name}: {err}"));
            }
        }
        self.message = if failed.is_empty() {
            "pasted".into()
        } else {
            format!("paste failed: {}", failed.join("; "))
        };
        if cut {
            self.clipboard = Clipboard::Empty;
        }
        self.reload(self.focus);
    }

    fn upload_selected(&mut self) {
        let Some(name) = self.panes[0].selected_entry().map(|e| e.name.to_string()) else {
            return;
        };
        let Location::Local(dir) = self.panes[0].location.clone() else {
            return;
        };
        let Location::Remote(text) = self.panes[1].location.clone() else {
            return;
        };
        let source = dir.join(&name);
        let Ok(bytes) = std::fs::read(&source) else {
            return;
        };
        let result = self
            .remote_url(&text)
            .map(|u| {
                let mut body = Upload(bytes.clone(), 0);
                r(self.remotes.upload_file(
                    &source,
                    &u.join(&name),
                    &mut body,
                    bytes.len() as u64,
                    &NoProgress,
                ))
            })
            .unwrap_or_else(|| Err(anyhow!("bad URL")));
        self.message = match result {
            Ok(()) => format!("uploaded {name}"),
            Err(err) => format!("upload failed: {err}"),
        };
        self.reload(1);
    }

    fn sign_in(&mut self) {
        let text = self.pane().location.label();
        let Some(url) = self.remote_url(&text) else {
            self.message = "not a remote location".into();
            return;
        };
        let secret = self.input.clone();
        match r(self.remotes.sign_in(&url, Some(secret), false)) {
            Ok(_) => self.message = "signed in".into(),
            Err(err) => self.message = format!("sign-in failed: {err}"),
        }
        self.reload(self.focus);
    }

    fn handle_key(&mut self, code: KeyCode) {
        if self.show_help {
            if matches!(code, KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q')) {
                self.show_help = false;
            }
            return;
        }
        if !matches!(self.prompt, Prompt::None) {
            match code {
                KeyCode::Esc => {
                    self.prompt = Prompt::None;
                    self.input.clear();
                }
                KeyCode::Enter => {
                    let input = self.input.clone();
                    let prompt = std::mem::replace(&mut self.prompt, Prompt::None);
                    self.input.clear();
                    match prompt {
                        Prompt::Filter => self.pane_mut().filter = input,
                        Prompt::Mkdir => {
                            self.input = input;
                            self.make_dir();
                        }
                        Prompt::Rename => {
                            self.input = input;
                            self.rename_selected();
                        }
                        Prompt::SignIn => {
                            self.input = input;
                            self.sign_in();
                        }
                        Prompt::Delete => {
                            if input.eq_ignore_ascii_case("y") {
                                self.delete_selected();
                            }
                        }
                        Prompt::None => {}
                    }
                }
                KeyCode::Backspace => {
                    self.input.pop();
                }
                KeyCode::Char(c) => self.input.push(c),
                _ => {}
            }
            return;
        }
        match code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Tab => {
                self.focus = 1 - self.focus;
                self.message = self.pane().location.label();
            }
            KeyCode::Char('j') | KeyCode::Down => self.pane_mut().move_by(1),
            KeyCode::Char('k') | KeyCode::Up => self.pane_mut().move_by(-1),
            KeyCode::Char('g') | KeyCode::Home => self.pane_mut().selected = 0,
            KeyCode::Char('G') | KeyCode::End => {
                let len = self.pane().entries.len();
                if len > 0 {
                    self.pane_mut().selected = len - 1;
                }
            }
            KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => self.enter(),
            KeyCode::Char('h') | KeyCode::Backspace | KeyCode::Left => self.parent(),
            KeyCode::Char('r') => self.reload(self.focus),
            KeyCode::Char('s') => {
                let pane = self.pane_mut();
                pane.sort = pane.sort.next();
                self.reload(self.focus);
            }
            KeyCode::Char('/') => {
                self.prompt = Prompt::Filter;
                self.input = self.pane().filter.clone();
            }
            KeyCode::Char('m') => {
                if let Some(name) = self.pane().selected_entry().map(|e| e.name.to_string()) {
                    if !self.marks.remove(&name) {
                        self.marks.insert(name);
                    }
                }
            }
            KeyCode::Char('d') => {
                self.prompt = Prompt::Delete;
                self.input.clear();
            }
            KeyCode::Char('a') => {
                self.prompt = Prompt::Mkdir;
                self.input.clear();
            }
            KeyCode::Char('R') => {
                self.prompt = Prompt::Rename;
                self.input = self
                    .pane()
                    .selected_entry()
                    .map(|e| e.name.to_string())
                    .unwrap_or_default();
            }
            KeyCode::Char('c') => self.copy_or_cut(false),
            KeyCode::Char('x') => self.copy_or_cut(true),
            KeyCode::Char('p') => self.paste(),
            KeyCode::Char('u') => self.upload_selected(),
            KeyCode::Char('i') => {
                self.prompt = Prompt::SignIn;
                self.input.clear();
            }
            KeyCode::Char('o') => {
                let (location, name) = {
                    let pane = self.pane();
                    (
                        pane.location.clone(),
                        pane.selected_entry().map(|e| e.name.to_string()),
                    )
                };
                let Some(name) = name else { return };
                match location {
                    Location::Local(dir) => self.open_path(&dir.join(&name)),
                    Location::Remote(text) => {
                        if let Some(url) = self.remote_url(&text) {
                            self.open_remote(&url.join(&name), &name);
                        }
                    }
                }
            }
            KeyCode::Char('?') => self.show_help = true,
            _ => {}
        }
    }
}

fn r<T>(value: RemoteResult<T>) -> Result<T> {
    value.map_err(|err| anyhow!("{err}"))
}

fn local_list(path: &Path) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for item in std::fs::read_dir(path)? {
        let item = item?;
        let meta = item.metadata()?;
        let kind = if meta.is_dir() {
            EntryKind::Dir
        } else if meta.is_file() {
            EntryKind::File
        } else {
            EntryKind::Link { is_dir: false }
        };
        let modified = meta.modified().ok();
        entries.push(Entry::new(
            item.file_name().to_string_lossy().into_owned(),
            kind,
            if kind == EntryKind::File {
                meta.len()
            } else {
                0
            },
            modified,
            meta.file_attributes(),
        ));
    }
    Ok(entries)
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for item in std::fs::read_dir(from)? {
        let item = item?;
        let next = to.join(item.file_name());
        if item.path().is_dir() {
            copy_dir(&item.path(), &next)?;
        } else {
            std::fs::copy(item.path(), next)?;
        }
    }
    Ok(())
}

fn shell_open(path: &str) -> Result<()> {
    std::process::Command::new("explorer.exe")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|err| anyhow!("open failed: {err}"))
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

fn format_time(time: Option<SystemTime>) -> String {
    let Some(time) = time else { return "-".into() };
    let Ok(duration) = time.duration_since(UNIX_EPOCH) else {
        return "-".into();
    };
    let days = (duration.as_secs() / 86_400) as i64;
    let secs = duration.as_secs() % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        secs / 3600,
        (secs % 3600) / 60
    )
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

fn draw(frame: &mut Frame, app: &App) {
    let size = frame.area();
    frame.render_widget(Clear, size);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(2),
        ])
        .split(size);
    let title = Line::from(vec![
        Span::styled(
            "Arke CUI",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  |  "),
        Span::raw(app.panes[app.focus].location.label()),
    ]);
    frame.render_widget(Paragraph::new(title), chunks[0]);
    let panes = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(chunks[1]);
    for (i, area) in panes.iter().enumerate() {
        draw_pane(frame, app, i, *area);
    }
    let footer = if matches!(app.prompt, Prompt::None) {
        format!("{}  |  ? help  q quit", app.message)
    } else {
        format!("> {}", app.input)
    };
    frame.render_widget(Paragraph::new(footer), chunks[2]);
    if app.show_help {
        draw_help(frame);
    }
}

fn draw_pane(frame: &mut Frame, app: &App, index: usize, area: Rect) {
    let pane = &app.panes[index];
    let active = index == app.focus;
    let border = Block::default()
        .borders(Borders::ALL)
        .title(if pane.location.is_remote() {
            "WebDAV"
        } else {
            "Local"
        })
        .border_style(if active {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default()
        });
    let inner = border.inner(area);
    frame.render_widget(border, area);
    let filter = pane.filter.to_ascii_lowercase();
    let items: Vec<ListItem> = pane
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| filter.is_empty() || e.name.to_ascii_lowercase().contains(&filter))
        .map(|(i, e)| {
            let mark = if app.marks.contains(e.name.as_ref()) {
                "*"
            } else {
                " "
            };
            let icon = match e.kind {
                EntryKind::Dir => "/",
                EntryKind::File => " ",
                EntryKind::Link { is_dir: true } => "@",
                EntryKind::Link { is_dir: false } => "@",
            };
            let name = format!("{mark}{icon} {}", e.name);
            let meta = if e.kind == EntryKind::File {
                format!("{}  {}", human_size(e.size), format_time(e.modified))
            } else {
                format_time(e.modified)
            };
            let style = if i == pane.selected && active {
                Style::default().fg(Color::Black).bg(Color::Yellow)
            } else if e.kind == EntryKind::Dir {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default()
            };
            ListItem::new(Line::from(vec![
                Span::styled(name, style),
                Span::raw("  "),
                Span::styled(meta, style),
            ]))
        })
        .collect();
    let list = List::new(items);
    frame.render_widget(list, inner);
}

fn draw_help(frame: &mut Frame) {
    let area = Rect {
        x: 8,
        y: 4,
        width: frame.area().width.saturating_sub(16).min(76),
        height: frame.area().height.saturating_sub(8).min(22),
    };
    frame.render_widget(Clear, area);
    let text = "j/k move  Enter/l open  h/Backspace parent  Tab switch pane\n\
                g/G first/last  / filter  s sort  r reload  m mark\n\
                d delete  a mkdir  R rename  c/x/p copy/cut/paste\n\
                u upload local selection to remote pane  i sign in\n\
                o open with system app  ? close help  q quit";
    frame.render_widget(
        Paragraph::new(text).block(
            Block::default()
                .borders(Borders::ALL)
                .title("Arke CUI help"),
        ),
        area,
    );
}
