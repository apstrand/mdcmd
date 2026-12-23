use std::path::{Path, PathBuf};
use std::fs;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use ratatui::{
    buffer::CellDiffOption,
    layout::{Constraint, Direction, Layout, Rect, Size},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, BorderType, Borders, Clear, List, ListItem, ListState, Padding, Paragraph, Wrap},
    Frame,
};
use crossterm::event::{self, KeyCode, KeyModifiers};
use anyhow::Result;
use notify::Watcher;
use ratatui_image::{Resize, StatefulImage};
use ratatui_image::sliced::{SignedPosition, SlicedImage, SlicedProtocol};
use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
use tui_term::widget::PseudoTerminal;

use crate::config::{Config, PinnedItem, ViewMode};
use crate::markdown::parse_markdown;
use crate::palette::Palette;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ActiveSection {
    Workspaces,
    Folders,
    Viewer,
}

/// Reading modes cycled through with `f` in the viewer.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum FullscreenMode {
    #[default]
    Off,
    /// No sidebar/status bar; text centered in a comfortable reading column.
    Margins,
    /// No sidebar/status bar; no margins, wraps only at the terminal edge.
    NoMargins,
}

impl FullscreenMode {
    fn next(self) -> Self {
        match self {
            FullscreenMode::Off => FullscreenMode::Margins,
            FullscreenMode::Margins => FullscreenMode::NoMargins,
            FullscreenMode::NoMargins => FullscreenMode::Off,
        }
    }
}

#[derive(Clone, Debug)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
}

#[derive(Clone, Debug)]
pub struct TuiTreeNode {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub depth: usize,
    pub parent_path: Option<PathBuf>,
}

/// A text editor running in a real PTY, embedded inline in the viewer pane
/// instead of taking over the whole screen. `master` is kept around (rather
/// than only cloning a reader/writer from it) purely so we can call
/// `resize()` on it whenever the viewer pane's area changes.
pub struct PtySession {
    master: Box<dyn portable_pty::MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    parser: Arc<RwLock<vt100::Parser>>,
    exited: Arc<AtomicBool>,
    cols: u16,
    rows: u16,
}

impl PtySession {
    fn resize(&mut self, cols: u16, rows: u16) {
        if cols == self.cols && rows == self.rows || cols == 0 || rows == 0 {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        let _ = self.master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
        if let Ok(mut parser) = self.parser.write() {
            parser.screen_mut().set_size(rows, cols);
        }
    }
}

/// A decoded image referenced by `![alt](src)` in the markdown source,
/// positioned inline in the rendered `Text`. `line` indexes into
/// `AppState::file_content`, at a one-line placeholder that has been padded
/// out to `rows` blank lines to reserve vertical space for the image.
pub struct InlineImage {
    line: usize,
    rows: u16,
    /// A `SlicedProtocol` (rather than the `StatefulProtocol` used for
    /// standalone media files) so partially-scrolled images are cropped to
    /// their visible rows instead of only rendering once fully in view.
    protocol: Option<SlicedProtocol>,
}

pub struct AppState {
    pub config: Config,
    pub current_dir: PathBuf,
    pub entries: Vec<FileEntry>,
    pub workspace_index: usize,
    pub folder_index: usize,
    pub active_section: ActiveSection,
    pub selected_file: Option<PathBuf>,
    pub file_content: Option<Text<'static>>,
    pub file_lines_count: usize,
    pub line_map: Vec<usize>,
    pub image_blocks: Vec<InlineImage>,
    /// Every `[text](url)` link found in the current file, in document
    /// order, with `line` adjusted for any blank rows `load_inline_images`
    /// spliced in ahead of it. Used post-render to make the matching
    /// on-screen cells clickable (see `render_hyperlinks`).
    pub links: Vec<crate::markdown::LinkRef>,
    pub scroll_offset: usize,
    pub error: Option<String>,
    pub quit: bool,
    pub palette: Palette,
    pub open_files: Vec<PathBuf>,
    pub needs_clear: bool,
    pub view_mode: ViewMode,
    pub expanded_paths: std::collections::HashSet<PathBuf>,
    pub search_active: bool,
    pub search_input: String,
    pub search_query: Option<String>,
    /// Content search within the Viewer pane ('/' n/p Esc), distinct from
    /// `search_active`/`search_query` above which filter the Folders list.
    pub view_search_active: bool,
    pub view_search_input: String,
    pub view_search_query: Option<String>,
    /// (line index into `file_content`, start byte, end byte) for every
    /// match of `view_search_query`, in top-to-bottom order.
    pub view_search_matches: Vec<(usize, usize, usize)>,
    pub view_search_current: usize,
    pub create_active: bool,
    pub create_input: String,
    pub create_is_dir: bool,
    pub status_message: Option<String>,
    pub workspace_list_state: ListState,
    pub folder_list_state: ListState,
    pub cached_search_results: Option<Vec<FileEntry>>,
    pub help_active: bool,
    pub gui_missing_active: bool,
    pub fullscreen: FullscreenMode,
    pub image_picker: ratatui_image::picker::Picker,
    pub image_protocol: Option<ratatui_image::protocol::StatefulProtocol>,
    pub pty_session: Option<PtySession>,
    pub last_content_area: Rect,
    /// The inner (border- and padding-excluded) rect the viewer text was
    /// last rendered into, in whichever layout is active — normal panes or
    /// either fullscreen reading mode. Scrolling clamps against this so a
    /// page-down can't run past the end of the document into blank space.
    pub last_viewer_inner: Rect,
    /// Total wrapped-row height of the document as last rendered, measured
    /// against `last_viewer_inner` and on the exact `Text` the viewer drew —
    /// which is not always `file_content` (search highlighting, and the
    /// raw-markdown link expansion the no-margins reading mode applies).
    pub last_doc_rows: usize,
    /// The viewer inner width `image_blocks` was last sized for. Compared
    /// against the current width each frame so images get relaid-out after
    /// a resize instead of keeping stale, wrongly-proportioned reserved
    /// rows — including right after startup, when a file passed on the
    /// command line is loaded before the real terminal size is known.
    pub image_layout_width: u16,
    /// Filesystem watcher for `watched_dir`, kept alive so it keeps
    /// delivering events; dropped/recreated whenever `current_dir` changes.
    watcher: Option<notify::RecommendedWatcher>,
    watch_rx: Option<std::sync::mpsc::Receiver<notify::Result<notify::Event>>>,
    watched_dir: Option<PathBuf>,
    /// Second watcher, on the directory holding `selected_file`, so the viewer
    /// follows the file it is showing. A separate watcher because the viewed
    /// file is not always inside `current_dir` (browsing moves on while the
    /// file stays open), and it watches the parent directory rather than the
    /// file itself because editors typically save by writing a temporary file
    /// and renaming it over the original, which a watch on the file's own
    /// inode stops seeing.
    file_watcher: Option<notify::RecommendedWatcher>,
    file_watch_rx: Option<std::sync::mpsc::Receiver<notify::Result<notify::Event>>>,
    watched_file_dir: Option<PathBuf>,
    /// When set, `draw` skips rendering image widgets entirely (everything
    /// else draws normally). Used by the tmux image-positioning workaround
    /// in `main.rs`: it draws once with this set to settle layout/cursor
    /// state, flushes, waits briefly, then draws again with it cleared so
    /// only the image's cells actually hit the wire on that second write.
    pub suppress_images_this_frame: bool,
    /// Set by Ctrl-Z and cleared by `main.rs` once it has torn down the
    /// terminal, raised SIGTSTP, and set it back up again after the process
    /// resumes. Raw mode disables the kernel's own SIGTSTP delivery for
    /// Ctrl-Z, so without this the keypress would just be swallowed.
    pub suspend_requested: bool,
    /// Set by `U` on the help/welcome screen; `main.rs` leaves the TUI, runs
    /// the self-update and restarts.
    pub update_requested: bool,
    /// Set when a command-line file argument was just created because it
    /// didn't exist yet (see `main.rs::prompt_create_missing_path`).
    /// Consumed by `main.rs` right after the first draw — by which point
    /// `last_content_area` reflects the real terminal size — to drop
    /// straight into the editor instead of showing an empty viewer for a
    /// file that has no content yet.
    pub pending_edit: bool,
}


impl AppState {
    pub fn new(initial_path: Option<PathBuf>, open_new_file_in_editor: bool) -> Self {
        let config = Config::load();
        
        let start_path = initial_path
            .or_else(|| dirs::home_dir())
            .unwrap_or_else(|| PathBuf::from("."));
            
        let start_path = fs::canonicalize(&start_path)
            .unwrap_or(start_path);

        let mut initial_file = None;
        let current_dir = if start_path.is_file() {
            initial_file = Some(start_path.clone());
            start_path.parent().unwrap_or(&start_path).to_path_buf()
        } else {
            start_path
        };

        let view_mode = config.view_mode;
        // Queries the terminal for graphics-protocol support (Kitty/Sixel/iTerm2), cell
        // pixel size, and background color (OSC 11) in a single stdio round-trip; falls
        // back to a halfblocks approximation when the terminal doesn't answer (e.g. it
        // isn't a real TTY, or doesn't support any image protocol). Bundling the
        // background-color query here rather than issuing it separately avoids a race
        // where a slow reply (e.g. over SSH) arrives after its own query gave up and gets
        // consumed by this one's parser instead, which was breaking image-protocol
        // detection over SSH.
        //
        // WezTerm answers the Kitty query but its unicode-placeholder support (which
        // ratatui-image's Kitty renderer relies on) breaks over SSH; ratatui-image
        // detects it by XTVERSION, a live query that survives SSH and tmux, and falls
        // back to iTerm2 on its own.
        let (image_picker, capabilities) =
            ratatui_image::picker::Picker::from_query_stdio_with_options(
                ratatui_image::picker::cap_parser::QueryStdioOptions {
                    terminal_background_color_osc: true,
                    ..Default::default()
                },
            )
            .unwrap_or_else(|_| (ratatui_image::picker::Picker::halfblocks(), Vec::new()));
        let bg_rgb = capabilities
            .iter()
            .find_map(|cap| {
                if let ratatui_image::picker::Capability::Background(r, g, b) = *cap {
                    Some((r, g, b))
                } else {
                    None
                }
            })
            // Inside tmux the bundled query above never learns the background:
            // it goes out through tmux's passthrough envelope, and tmux eats the
            // terminal's OSC 11 reply before it can reach this pane. Asking again
            // without the envelope gets an answer from tmux itself, so a light
            // terminal doesn't silently fall through to the dark palette.
            .or_else(crate::termquery::query_background);
        let palette = Palette::detect(bg_rgb);
        let mut app = Self {
            config,
            current_dir,
            entries: Vec::new(),
            workspace_index: 0,
            folder_index: 0,
            active_section: ActiveSection::Folders,
            selected_file: None,
            file_content: None,
            file_lines_count: 0,
            line_map: Vec::new(),
            image_blocks: Vec::new(),
            links: Vec::new(),
            scroll_offset: 0,
            error: None,
            quit: false,
            palette,
            open_files: Vec::new(),
            needs_clear: false,
            view_mode,
            expanded_paths: std::collections::HashSet::new(),
            search_active: false,
            search_input: String::new(),
            search_query: None,
            view_search_active: false,
            view_search_input: String::new(),
            view_search_query: None,
            view_search_matches: Vec::new(),
            view_search_current: 0,
            create_active: false,
            create_input: String::new(),
            create_is_dir: false,
            status_message: None,
            workspace_list_state: ListState::default(),
            folder_list_state: ListState::default(),
            cached_search_results: None,
            help_active: false,
            gui_missing_active: false,
            fullscreen: FullscreenMode::Off,
            image_picker,
            image_protocol: None,
            pty_session: None,
            last_content_area: Rect::new(0, 0, 80, 24),
            last_viewer_inner: Rect::new(0, 0, 78, 22),
            last_doc_rows: 0,
            image_layout_width: 0,
            watcher: None,
            watch_rx: None,
            watched_dir: None,
            file_watcher: None,
            file_watch_rx: None,
            watched_file_dir: None,
            suppress_images_this_frame: false,
            suspend_requested: false,
            update_requested: false,
            pending_edit: false,
        };

        app.reload_directory();

        if let Some(file) = initial_file {
            app.select_file(file);
            app.active_section = ActiveSection::Viewer;
            if open_new_file_in_editor {
                app.pending_edit = true;
            } else {
                app.fullscreen = FullscreenMode::Margins;
            }
        }

        app
    }

    pub fn get_sorted_workspaces(&self) -> Vec<PinnedItem> {
        let mut items = self.config.pinned_workspaces.clone();
        items.sort_by(|a, b| {
            if a.is_dir && !b.is_dir {
                std::cmp::Ordering::Greater
            } else if !a.is_dir && b.is_dir {
                std::cmp::Ordering::Less
            } else {
                a.path.to_lowercase().cmp(&b.path.to_lowercase())
            }
        });
        items
    }

    pub fn activate_workspace_at_index(&mut self, idx: usize) {
        let workspaces = self.get_sorted_workspaces();
        if idx < workspaces.len() {
            let item = &workspaces[idx];
            let path = PathBuf::from(&item.path);
            if path.exists() {
                if item.is_dir {
                    self.current_dir = path;
                    self.reload_directory();
                    self.active_section = ActiveSection::Folders;
                    self.folder_index = 0;
                    if self.view_mode == ViewMode::Tree {
                        self.expanded_paths.clear();
                    }
                } else {
                    self.select_file(path);
                }
                self.clamp_folder_index();
            }
        }
    }

    pub fn clamp_folder_index(&mut self) {
        if let Some(ref query) = self.search_query {
            let count = self.get_search_results(query).len();
            if count == 0 {
                self.folder_index = 0;
            } else if self.folder_index >= count {
                self.folder_index = count.saturating_sub(1);
            }
            return;
        }

        match self.view_mode {
            ViewMode::List => {
                if self.entries.is_empty() {
                    self.folder_index = 0;
                } else if self.folder_index >= self.entries.len() {
                    self.folder_index = self.entries.len().saturating_sub(1);
                }
            }
            ViewMode::Tree => {
                let count = self.get_flat_tree().len();
                if count == 0 {
                    self.folder_index = 0;
                } else if self.folder_index >= count {
                    self.folder_index = count.saturating_sub(1);
                }
            }
        }
    }


    pub fn get_flat_tree(&self) -> Vec<TuiTreeNode> {
        let mut nodes = Vec::new();
        self.traverse_tree(&self.current_dir, 0, &mut nodes);
        nodes
    }

    fn traverse_tree(&self, dir: &Path, depth: usize, nodes: &mut Vec<TuiTreeNode>) {
        if let Ok(entries) = list_directory(dir) {
            for entry in entries {
                let path = PathBuf::from(&entry.path);
                nodes.push(TuiTreeNode {
                    name: entry.name,
                    path: path.clone(),
                    is_dir: entry.is_dir,
                    depth,
                    parent_path: Some(dir.to_path_buf()),
                });
                
                if entry.is_dir && self.expanded_paths.contains(&path) {
                    self.traverse_tree(&path, depth + 1, nodes);
                }
            }
        }
    }

    #[allow(dead_code)]
    pub fn toggle_expand(&mut self, path: PathBuf) {
        if self.expanded_paths.contains(&path) {
            self.expanded_paths.remove(&path);
        } else {
            self.expanded_paths.insert(path);
        }
        self.clamp_folder_index();
    }

    pub fn get_search_results(&self, query: &str) -> Vec<FileEntry> {
        let mut results = Vec::new();
        let query_lower = query.to_lowercase();
        self.walk_search_local(&self.current_dir, &query_lower, &mut results);
        
        results.sort_by(|a, b| {
            if a.is_dir && !b.is_dir {
                std::cmp::Ordering::Less
            } else if !a.is_dir && b.is_dir {
                std::cmp::Ordering::Greater
            } else {
                a.name.to_lowercase().cmp(&b.name.to_lowercase())
            }
        });
        results
    }

    /// Keeps `cached_search_results` — what the folder pane actually renders
    /// and navigates — in sync with `search_query`. Must be called after any
    /// change to `search_query` so filtering stays live as the user types.
    fn refresh_search_cache(&mut self) {
        self.cached_search_results = self.search_query.as_ref().map(|q| self.get_search_results(q));
    }

    fn walk_search_local(&self, dir: &Path, query_lower: &str, results: &mut Vec<FileEntry>) {
        if let Ok(entries) = list_directory(dir) {
            for entry in entries {
                let path = PathBuf::from(&entry.path);
                if entry.name.to_lowercase().contains(query_lower) {
                    results.push(entry.clone());
                }
                if entry.is_dir {
                    self.walk_search_local(&path, query_lower, results);
                }
            }
        }
    }

    fn handle_key_search_input(&mut self, key: event::KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Esc => {
                self.search_active = false;
                self.search_query = None;
                self.search_input.clear();
                self.folder_index = 0;
                self.refresh_search_cache();
                self.clamp_folder_index();
            }
            KeyCode::Enter => {
                self.search_active = false;
                if !self.search_input.is_empty() {
                    self.search_query = Some(self.search_input.clone());
                } else {
                    self.search_query = None;
                }
                self.folder_index = 0;
                self.refresh_search_cache();
                self.clamp_folder_index();
            }
            KeyCode::Backspace => {
                self.search_input.pop();
                self.search_query = if self.search_input.is_empty() {
                    None
                } else {
                    Some(self.search_input.clone())
                };
                self.folder_index = 0;
                self.refresh_search_cache();
                self.clamp_folder_index();
            }
            KeyCode::Char(c) => {
                self.search_input.push(c);
                self.search_query = Some(self.search_input.clone());
                self.folder_index = 0;
                self.refresh_search_cache();
                self.clamp_folder_index();
            }
            _ => {}
        }
        Ok(())
    }

    /// Recomputes `view_search_matches` from `view_search_input` against the
    /// currently rendered `file_content`. Called live on every keystroke so
    /// highlighting stays in sync as the user types, mirroring the folder
    /// search's incremental filtering above.
    fn recompute_view_search(&mut self) {
        self.view_search_matches.clear();
        if self.view_search_input.is_empty() {
            return;
        }
        if let Some(content) = &self.file_content {
            for (line_idx, line) in content.lines.iter().enumerate() {
                let line_text = line.to_string();
                for (start, end) in find_matches_in_line(&line_text, &self.view_search_input) {
                    self.view_search_matches.push((line_idx, start, end));
                }
            }
        }
    }

    /// Scrolls so match `idx` is at the top of the viewer pane.
    fn jump_to_view_match(&mut self, idx: usize) {
        let Some(&(line_idx, _, _)) = self.view_search_matches.get(idx) else {
            return;
        };
        self.view_search_current = idx;
        if let Some(text) = &self.file_content {
            let width = self.viewer_wrap_width();
            let target = wrapped_row_offset(text, line_idx, width) as usize;
            self.scroll_offset = target.min(self.max_scroll());
        }
    }

    /// While typing a query, jumps to the first match at or after the
    /// current scroll position (vim-style incremental search) instead of
    /// always snapping back to the very first match in the file.
    fn jump_to_nearest_view_match(&mut self) {
        if self.view_search_matches.is_empty() {
            return;
        }
        let width = self.viewer_wrap_width();
        let from_line = self
            .file_content
            .as_ref()
            .map(|t| rendered_line_for_scroll(t, self.scroll_offset, width))
            .unwrap_or(0);
        let idx = self
            .view_search_matches
            .iter()
            .position(|&(line, _, _)| line >= from_line)
            .unwrap_or(0);
        self.jump_to_view_match(idx);
    }

    /// Clears an in-progress or confirmed Viewer content search, dropping
    /// all match highlighting.
    fn clear_view_search(&mut self) {
        self.view_search_input.clear();
        self.view_search_query = None;
        self.view_search_matches.clear();
        self.view_search_current = 0;
    }

    /// Advances to the next (or, with `forward: false`, previous) content
    /// search match, wrapping around at either end.
    fn jump_view_search(&mut self, forward: bool) {
        let n = self.view_search_matches.len();
        if n == 0 {
            self.status_message = Some("No matches".to_string());
            return;
        }
        let idx = if forward {
            (self.view_search_current + 1) % n
        } else {
            (self.view_search_current + n - 1) % n
        };
        self.jump_to_view_match(idx);
        self.status_message = Some(format!("Match {}/{}", idx + 1, n));
    }

    fn handle_key_view_search_input(&mut self, key: event::KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Esc => {
                self.view_search_active = false;
                self.clear_view_search();
            }
            KeyCode::Enter => {
                self.view_search_active = false;
                if self.view_search_matches.is_empty() {
                    self.status_message = Some(format!("No matches for \"{}\"", self.view_search_input));
                    self.view_search_query = None;
                } else {
                    self.view_search_query = Some(self.view_search_input.clone());
                    let n = self.view_search_matches.len();
                    self.status_message = Some(format!(
                        "{} match{} for \"{}\"",
                        n,
                        if n == 1 { "" } else { "es" },
                        self.view_search_input
                    ));
                }
            }
            KeyCode::Backspace => {
                self.view_search_input.pop();
                self.recompute_view_search();
                self.jump_to_nearest_view_match();
            }
            KeyCode::Char(c) => {
                self.view_search_input.push(c);
                self.recompute_view_search();
                self.jump_to_nearest_view_match();
            }
            _ => {}
        }
        Ok(())
    }


    fn handle_key_create_input(&mut self, key: event::KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Esc => {
                self.create_active = false;
                self.create_input.clear();
            }
            KeyCode::Enter => {
                let name = self.create_input.trim().to_string();
                self.create_active = false;
                self.create_input.clear();
                if !name.is_empty() {
                    let new_path = self.current_dir.join(&name);
                    if new_path.exists() {
                        let kind = if self.create_is_dir { "Folder" } else { "File" };
                        self.error = Some(format!("{} already exists: {}", kind, name));
                    } else if self.create_is_dir {
                        match fs::create_dir_all(&new_path) {
                            Ok(_) => {
                                self.reload_directory();
                                self.status_message = Some(format!("Created folder: {}", name));
                                if let Some(idx) = self.entries.iter().position(|e| PathBuf::from(&e.path) == new_path) {
                                    self.folder_index = idx;
                                }
                            }
                            Err(e) => {
                                self.error = Some(format!("Error creating folder: {}", e));
                            }
                        }
                    } else {
                        if let Some(parent) = new_path.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        match fs::write(&new_path, "") {
                            Ok(_) => {
                                self.reload_directory();
                                self.select_file(new_path);
                                return self.edit_current_file();
                            }
                            Err(e) => {
                                self.error = Some(format!("Error creating file: {}", e));
                            }
                        }
                    }
                }
            }
            KeyCode::Backspace => {
                self.create_input.pop();
            }
            KeyCode::Char(c) => {
                self.create_input.push(c);
            }
            _ => {}
        }
        Ok(())
    }

    /// Copy the given text to the OS clipboard via the platform utility.
    fn copy_to_clipboard(&mut self, text: &str) {
        use std::process::{Command, Stdio};
        use std::io::Write as _;

        #[cfg(target_os = "macos")]
        let candidates: &[(&str, &[&str])] = &[("pbcopy", &[])];
        #[cfg(target_os = "windows")]
        let candidates: &[(&str, &[&str])] = &[("clip", &[])];
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let candidates: &[(&str, &[&str])] = &[("wl-copy", &[]), ("xclip", &["-selection", "clipboard"])];

        for (cmd, args) in candidates {
            let child = Command::new(cmd)
                .args(*args)
                .stdin(Stdio::piped())
                .spawn();
            if let Ok(mut child) = child {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(text.as_bytes());
                }
                let _ = child.wait();
                self.status_message = Some(format!("Copied: {}", text));
                return;
            }
        }
        self.error = Some("No clipboard utility found".to_string());
    }

    /// Path of the currently focused folder entry (or selected file as fallback).
    fn focused_path(&self) -> Option<PathBuf> {
        if let Some(ref query) = self.search_query {
            let results = self.get_search_results(query);
            return results.get(self.folder_index).map(|e| PathBuf::from(&e.path));
        }
        match self.view_mode {
            ViewMode::List => self
                .entries
                .get(self.folder_index)
                .map(|e| PathBuf::from(&e.path)),
            ViewMode::Tree => self
                .get_flat_tree()
                .get(self.folder_index)
                .map(|n| n.path.clone()),
        }
    }

    /// Path to copy for the 'y'/'Y' shortcuts: the open file when focused on the
    /// viewer, otherwise the highlighted folder entry.
    fn copy_target(&self) -> Option<PathBuf> {
        if self.active_section == ActiveSection::Viewer {
            self.selected_file.clone()
        } else {
            self.focused_path().or_else(|| self.selected_file.clone())
        }
    }

    /// Navigate to the parent of the current directory, keeping the cursor on the
    /// directory we came from. Works in both List and Tree view.
    fn go_up_directory(&mut self) {
        let old_dir = self.current_dir.clone();
        if let Some(parent) = old_dir.parent() {
            self.current_dir = parent.to_path_buf();
            self.reload_directory();

            match self.view_mode {
                ViewMode::List => {
                    let old_name = old_dir.file_name().map(|n| n.to_string_lossy().into_owned());
                    self.folder_index = old_name
                        .and_then(|name| self.entries.iter().position(|e| e.is_dir && e.name == name))
                        .unwrap_or(0);
                }
                ViewMode::Tree => {
                    let flat_tree = self.get_flat_tree();
                    self.folder_index = flat_tree
                        .iter()
                        .position(|n| n.path == old_dir)
                        .unwrap_or(0);
                }
            }
            self.clamp_folder_index();
        }
    }

    /// (Re)arms the filesystem watcher on `current_dir` if it isn't already
    /// watching it. Cheap no-op when the directory hasn't changed, so it's
    /// safe to call from `reload_directory()` on every refresh.
    fn ensure_watcher(&mut self) {
        if self.watched_dir.as_deref() == Some(self.current_dir.as_path()) {
            return;
        }
        self.watcher = None;
        self.watch_rx = None;
        self.watched_dir = None;

        let (tx, rx) = std::sync::mpsc::channel();
        if let Ok(mut watcher) = notify::recommended_watcher(move |res| {
            let _ = tx.send(res);
        }) {
            if watcher.watch(&self.current_dir, notify::RecursiveMode::NonRecursive).is_ok() {
                self.watcher = Some(watcher);
                self.watch_rx = Some(rx);
                self.watched_dir = Some(self.current_dir.clone());
            }
        }
    }

    /// (Re)arms the watcher on the directory holding the file in the viewer.
    /// Like `ensure_watcher` this is a cheap no-op while that directory is
    /// unchanged, so it can be called from the main loop every iteration. It
    /// may end up watching the same directory as `watcher` does, which costs
    /// one extra (idle) watch and keeps the two concerns independent.
    fn ensure_file_watcher(&mut self) {
        let dir = self
            .selected_file
            .as_ref()
            .and_then(|p| p.parent())
            .map(|p| p.to_path_buf());
        if self.watched_file_dir == dir {
            return;
        }
        self.file_watcher = None;
        self.file_watch_rx = None;
        self.watched_file_dir = None;

        let Some(dir) = dir else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        if let Ok(mut watcher) = notify::recommended_watcher(move |res| {
            let _ = tx.send(res);
        }) {
            if watcher.watch(&dir, notify::RecursiveMode::NonRecursive).is_ok() {
                self.file_watcher = Some(watcher);
                self.file_watch_rx = Some(rx);
                self.watched_file_dir = Some(dir);
            }
        }
    }

    /// Drains any pending filesystem-change events for `current_dir` and the
    /// viewed file's directory, reloading the listing and/or the viewer if
    /// something changed. Called every iteration of the main loop so both stay
    /// live without user input; the Tree view already re-reads the filesystem
    /// on every draw.
    pub fn poll_fs_events(&mut self) {
        self.ensure_file_watcher();

        let mut dir_changed = false;
        let mut touched: Vec<PathBuf> = Vec::new();
        if let Some(rx) = &self.watch_rx {
            while let Ok(res) = rx.try_recv() {
                if let Ok(event) = res {
                    dir_changed = true;
                    touched.extend(event.paths);
                }
            }
        }
        if let Some(rx) = &self.file_watch_rx {
            while let Ok(res) = rx.try_recv() {
                if let Ok(event) = res {
                    touched.extend(event.paths);
                }
            }
        }

        if dir_changed {
            self.reload_directory();
            if let Some(q) = self.search_query.clone() {
                self.cached_search_results = Some(self.get_search_results(&q));
            }
        }

        // While the inline editor is running it owns the file, and the viewer
        // is reloaded from disk anyway once that session exits (see `draw`).
        let viewer_touched = self
            .selected_file
            .as_ref()
            .is_some_and(|path| touched.iter().any(|p| p == path));
        if viewer_touched && self.pty_session.is_none() {
            self.reload_selected_file();
        }
    }

    /// Re-reads the file in the viewer after it changed on disk, keeping the
    /// reading position and any active content search — unlike `select_file`,
    /// which starts the file over from the top.
    pub fn reload_selected_file(&mut self) {
        let Some(path) = self.selected_file.clone() else {
            return;
        };
        let path_str = path.to_string_lossy().into_owned();

        if is_media_file(&path_str) {
            if !is_video_file(&path_str) {
                // Keep the old frame if the new one can't be decoded yet (a
                // half-written image), rather than emptying the pane.
                if let Some(protocol) = image::ImageReader::open(&path)
                    .ok()
                    .and_then(|reader| reader.decode().ok())
                    .map(|img| self.image_picker.new_resize_protocol(img))
                {
                    self.image_protocol = Some(protocol);
                }
            }
            return;
        }

        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(_) => {
                // Deleted, replaced by a directory, or briefly unreadable
                // mid-write: say so but keep showing what was last read.
                self.status_message = Some("Viewed file is no longer readable".to_string());
                return;
            }
        };

        let parsed = parse_markdown(&content, &self.palette);
        let (text, line_map, image_blocks, links) = self.load_inline_images(&path, parsed);
        self.file_lines_count = text.lines.len();
        // Refresh the document height against the width last drawn so the
        // scroll position below is clamped to the *new* content, not the old.
        self.last_doc_rows =
            wrapped_row_offset(&text, text.lines.len(), self.viewer_wrap_width()) as usize;
        self.file_content = Some(text);
        self.line_map = line_map;
        self.image_blocks = image_blocks;
        self.links = links;
        self.image_layout_width = 0;
        self.scroll_offset = self.scroll_offset.min(self.max_scroll());
        self.error = None;
        if self.view_search_active || self.view_search_query.is_some() {
            self.recompute_view_search();
            if self.view_search_current >= self.view_search_matches.len() {
                self.view_search_current = 0;
            }
        }
        self.status_message = Some("Reloaded: file changed on disk".to_string());
    }

    pub fn reload_directory(&mut self) {
        self.ensure_watcher();
        match list_directory(&self.current_dir) {
            Ok(entries) => {
                self.entries = entries;
                if self.entries.is_empty() {
                    self.folder_index = 0;
                } else if self.folder_index >= self.entries.len() {
                    self.folder_index = self.entries.len() - 1;
                }
                self.error = None;
            }
            Err(e) => {
                self.entries = Vec::new();
                self.folder_index = 0;
                self.error = Some(format!("Error reading folder: {}", e));
            }
        }
    }

    pub fn select_file(&mut self, path: PathBuf) {
        self.view_search_active = false;
        self.clear_view_search();

        if !self.open_files.contains(&path) {
            self.open_files.push(path.clone());
        }

        if let Some(parent) = path.parent() {
            let canon_parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
            if self.current_dir != canon_parent {
                self.current_dir = canon_parent;
                self.reload_directory();
                if let Some(ref q) = self.search_query {
                    let results = self.get_search_results(q);
                    self.cached_search_results = Some(results);
                }
                
                if self.view_mode == ViewMode::Tree {
                    let mut p = parent.to_path_buf();
                    while p.starts_with(&self.current_dir) && p != self.current_dir {
                        self.expanded_paths.insert(p.clone());
                        if let Some(p_parent) = p.parent() {
                            p = p_parent.to_path_buf();
                        } else {
                            break;
                        }
                    }
                }
            }
        }

        match self.view_mode {
            ViewMode::List => {
                if let Some(pos) = self.entries.iter().position(|e| PathBuf::from(&e.path) == path) {
                    self.folder_index = pos;
                }
            }
            ViewMode::Tree => {
                let flat_tree = self.get_flat_tree();
                if let Some(pos) = flat_tree.iter().position(|n| n.path == path) {
                    self.folder_index = pos;
                }
            }
        }

        let path_str = path.to_string_lossy();
        if is_media_file(&path_str) {
            self.image_protocol = if is_video_file(&path_str) {
                None
            } else {
                image::ImageReader::open(&path)
                    .ok()
                    .and_then(|reader| reader.decode().ok())
                    .map(|img| self.image_picker.new_resize_protocol(img))
            };
            self.selected_file = Some(path);
            self.file_content = None;
            self.file_lines_count = 0;
            self.line_map = Vec::new();
            self.image_blocks = Vec::new();
            self.links = Vec::new();
            self.scroll_offset = 0;
            self.error = None;
            return;
        }

        self.image_protocol = None;

        match fs::read_to_string(&path) {
            Ok(content) => {
                let parsed = parse_markdown(&content, &self.palette);
                let (text, line_map, image_blocks, links) = self.load_inline_images(&path, parsed);
                self.file_lines_count = text.lines.len();
                self.file_content = Some(text);
                self.line_map = line_map;
                self.image_blocks = image_blocks;
                self.links = links;
                // Forces a relayout on the next draw() once the real viewer
                // width is known — `last_content_area` may still be the
                // startup placeholder right now (e.g. a file opened via a
                // command-line argument, before the first frame has drawn).
                self.image_layout_width = 0;
                self.selected_file = Some(path);
                self.scroll_offset = 0;
                self.error = None;
            }
            Err(e) => {
                self.selected_file = Some(path);
                self.file_content = None;
                self.file_lines_count = 0;
                self.line_map = Vec::new();
                self.image_blocks = Vec::new();
                self.links = Vec::new();
                self.scroll_offset = 0;
                self.error = Some(format!("Error opening file: {}", e));
            }
        }
    }

    /// Decodes each `![alt](src)` reference found by `parse_markdown`,
    /// resolves it relative to the markdown file's directory, and splices
    /// extra blank lines into the rendered `Text` to reserve enough rows to
    /// show it at a sensible aspect ratio. Remote (`http(s)://`) sources and
    /// anything that fails to decode are left as their placeholder line.
    fn load_inline_images(
        &self,
        file_path: &Path,
        parsed: crate::markdown::ParsedMarkdown,
    ) -> (Text<'static>, Vec<usize>, Vec<InlineImage>, Vec<crate::markdown::LinkRef>) {
        let crate::markdown::ParsedMarkdown { mut text, images, links, mut line_map } = parsed;
        if images.is_empty() {
            return (text, line_map, Vec::new(), links);
        }

        let base_dir = file_path.parent().map(Path::to_path_buf);
        // Matches `inner.width` in `render_inline_images` exactly (viewer
        // pane minus its 1-cell border on each side) so the rows reserved
        // here line up with the width the image actually renders at.
        let avail_cols = self.last_content_area.width.saturating_sub(2).clamp(20, 70);
        let font = self.image_picker.font_size();

        let mut image_blocks = Vec::new();
        // (original pre-splice line, blank rows inserted there) — used below
        // to shift `links[].line` by the same amount as any image reserved
        // rows that landed ahead of it, since both were collected in the
        // same original-line coordinate space by `parse_markdown`.
        let mut inserted_at = Vec::new();
        let mut offset = 0usize;
        for img_ref in images {
            let orig_line = img_ref.line;
            let line = img_ref.line + offset;
            let is_remote = img_ref.src.starts_with("http://") || img_ref.src.starts_with("https://");
            let resolved = if is_remote {
                None
            } else {
                let p = PathBuf::from(&img_ref.src);
                Some(if p.is_absolute() {
                    p
                } else {
                    base_dir.clone().unwrap_or_else(|| PathBuf::from(".")).join(p)
                })
            };

            let decoded = resolved
                .as_ref()
                .and_then(|p| image::ImageReader::open(p).ok())
                .and_then(|r| r.decode().ok());

            if let Some(img) = decoded {
                let (iw, ih) = (img.width().max(1), img.height().max(1));
                let px_w = avail_cols as u32 * font.width.max(1) as u32;
                let px_h = px_w * ih / iw;
                // No upper clamp beyond a sanity ceiling: images render
                // cropped to whatever's on-screen (see `render_inline_images`),
                // so a tall portrait image reserving many rows just scrolls
                // like any other content instead of needing to fit onscreen.
                let rows = px_h.div_ceil(font.height.max(1) as u32).clamp(4, 120) as u16;

                if rows > 1 {
                    let blank_count = (rows - 1) as usize;
                    for i in 0..blank_count {
                        text.lines.insert(line + 1 + i, Line::from(""));
                        line_map.insert(line + 1 + i, line_map[line]);
                    }
                    offset += blank_count;
                    inserted_at.push((orig_line, blank_count));
                }

                let size = Size::new(avail_cols, rows);
                if let Ok(protocol) = SlicedProtocol::new(&self.image_picker, img, Some(size)) {
                    image_blocks.push(InlineImage { line, rows, protocol: Some(protocol) });
                }
            }
        }

        let links = if inserted_at.is_empty() {
            links
        } else {
            let mut adjusted = Vec::with_capacity(links.len());
            let mut offset = 0usize;
            let mut inserted_iter = inserted_at.iter().peekable();
            for link in links {
                while let Some(&&(orig_line, blanks)) = inserted_iter.peek() {
                    if orig_line < link.line {
                        offset += blanks;
                        inserted_iter.next();
                    } else {
                        break;
                    }
                }
                adjusted.push(crate::markdown::LinkRef { line: link.line + offset, ..link });
            }
            adjusted
        };

        (text, line_map, image_blocks, links)
    }

    /// Re-parses the current file and re-runs `load_inline_images` against
    /// the current viewer width. Called from `draw()` whenever that width
    /// no longer matches what `image_blocks` was last sized for, since the
    /// reserved row count depends on it.
    fn relayout_inline_images(&mut self) {
        let Some(file_path) = self.selected_file.clone() else { return };
        if is_media_file(&file_path.to_string_lossy()) {
            return;
        }
        let Ok(content) = fs::read_to_string(&file_path) else { return };
        let parsed = parse_markdown(&content, &self.palette);
        let (text, line_map, image_blocks, links) = self.load_inline_images(&file_path, parsed);
        self.file_lines_count = text.lines.len();
        self.file_content = Some(text);
        self.line_map = line_map;
        self.image_blocks = image_blocks;
        self.links = links;
    }

    pub fn close_file(&mut self, path: PathBuf) {
        let index = self.open_files.iter().position(|p| p == &path);
        if let Some(idx) = index {
            self.open_files.remove(idx);
            
            if self.selected_file.as_ref() == Some(&path) {
                if !self.open_files.is_empty() {
                    let next_idx = idx.min(self.open_files.len() - 1);
                    let next_path = self.open_files[next_idx].clone();
                    self.select_file(next_path);
                } else {
                    self.selected_file = None;
                    self.file_content = None;
                    self.file_lines_count = 0;
                    self.line_map = Vec::new();
                    self.image_blocks = Vec::new();
                    self.links = Vec::new();
                    self.scroll_offset = 0;
                    self.error = None;
                }
            }
        }
    }

    pub fn open_terminal_in_current_dir(&mut self) -> Result<()> {
        let path = &self.current_dir;
        if !path.exists() || !path.is_dir() {
            self.error = Some("Current directory does not exist".to_string());
            return Ok(());
        }

        #[cfg(target_os = "macos")]
        {
            std::process::Command::new("open")
                .args(&["-a", "Terminal", &path.to_string_lossy()])
                .status()?;
        }
        
        #[cfg(target_os = "windows")]
        {
            std::process::Command::new("cmd")
                .args(&["/C", "start", "cmd.exe", "/K", &format!("cd /d {}", path.to_string_lossy())])
                .status()?;
        }

        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            // On Linux, try standard terminal emulators. A trailing '=' means
            // the flag and path must be joined into a single arg (Ghostty
            // parses its CLI flags like config keys and rejects the
            // space-separated form).
            let terminals = [
                ("gnome-terminal", "--working-directory"),
                ("xfce4-terminal", "--working-directory"),
                ("konsole", "--workdir"),
                ("alacritty", "--working-directory"),
                ("ghostty", "--working-directory="),
                ("xterm", "-working-directory"),
            ];

            let mut spawned = false;
            for (term, flag) in terminals.iter() {
                let mut cmd = std::process::Command::new(term);
                if let Some(prefix) = flag.strip_suffix('=') {
                    cmd.arg(format!("{}={}", prefix, path.to_string_lossy()));
                } else {
                    cmd.arg(*flag).arg(path);
                }
                if cmd.spawn().is_ok() {
                    spawned = true;
                    break;
                }
            }
            
            if !spawned {
                // Fallback for generic terminal emulator launcher
                let fallback = std::process::Command::new("x-terminal-emulator")
                    .args(&["-e", &format!("cd {} && exec sh", path.to_string_lossy())])
                    .spawn();
                if fallback.is_err() {
                    self.error = Some("No supported terminal emulator found".to_string());
                }
            }
        }

        Ok(())
    }

    /// Open `path` in the MarkDown Commander GUI. If the GUI app is not
    /// installed, show an info panel with a download link and install steps
    /// instead of silently failing.
    fn open_gui(&mut self, path: &str) {
        if is_gui_installed() {
            if let Err(e) = open_in_gui(path) {
                self.error = Some(format!("Failed to launch GUI: {}", e));
            }
        } else {
            self.gui_missing_active = true;
        }
    }

    pub fn handle_key(&mut self, key: event::KeyEvent) -> Result<()> {
        self.status_message = None;

        // While an inline editor session is running, every key goes straight
        // to it (mirroring tmux/embedded-terminal conventions) rather than
        // being interpreted as an mdc keybinding. The session tears itself
        // down automatically once the child process exits.
        if self.pty_session.is_some() {
            return self.handle_pty_key(key);
        }

        // Raw mode disables the terminal's own SIGTSTP delivery, so Ctrl-Z
        // would otherwise just be swallowed as an ordinary keypress. Ask
        // `main.rs` (which owns the terminal setup/teardown) to suspend the
        // process for us instead.
        if key.code == KeyCode::Char('z') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.suspend_requested = true;
            return Ok(());
        }

        if self.create_active {
            self.handle_key_create_input(key)?;
            return Ok(());
        }

        if self.search_active {
            self.handle_key_search_input(key)?;
            return Ok(());
        }

        if self.view_search_active {
            self.handle_key_view_search_input(key)?;
            return Ok(());
        }

        // Any key dismisses the "GUI not installed" info panel.
        if self.gui_missing_active {
            self.gui_missing_active = false;
            return Ok(());
        }

        // While the help box is open, Esc closes it rather than quitting.
        if self.help_active && key.code == KeyCode::Esc {
            self.help_active = false;
            return Ok(());
        }

        if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return Ok(());
        }

        match self.active_section {
            ActiveSection::Workspaces => self.handle_key_workspaces(key)?,
            ActiveSection::Folders => self.handle_key_folders(key)?,
            ActiveSection::Viewer => self.handle_key_viewer(key)?,
        }

        Ok(())
    }

    fn handle_global_keys(&mut self, key: event::KeyEvent) -> bool {
        if let KeyCode::Char(c) = key.code {
            let has_ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            let has_alt = key.modifiers.contains(KeyModifiers::ALT);
            let has_shift = key.modifiers.contains(KeyModifiers::SHIFT);

            if c.is_ascii_digit() && c != '0' {
                let index = (c as u8 - b'1') as usize;
                if (has_ctrl && has_shift) || (has_alt && has_shift) {
                    self.activate_workspace_at_index(index);
                    return true;
                } else if has_ctrl || has_alt {
                    if index < self.open_files.len() {
                        let path = self.open_files[index].clone();
                        self.select_file(path);
                    }
                    return true;
                }
            } else if let Some(digit_char) = symbol_to_digit(c) {
                let index = (digit_char as u8 - b'1') as usize;
                if has_ctrl || has_alt {
                    self.activate_workspace_at_index(index);
                    return true;
                }
            }
        }
        
        // `U` / `C` act on the install info shown on the help and welcome
        // screens, so they only do anything while that info is on screen.
        if self.help_active || self.selected_file.is_none() {
            match key.code {
                KeyCode::Char('U') => {
                    match crate::install::cached_status() {
                        Some(s) if s.update_command().is_some() => self.update_requested = true,
                        Some(_) => self.error = Some("Don't know how to update this install".to_string()),
                        None => self.status_message = Some("Still checking install status…".to_string()),
                    }
                    return true;
                }
                KeyCode::Char('C') => {
                    if let Some(cmd) = crate::install::cached_status().and_then(|s| s.update_command()) {
                        self.copy_to_clipboard(&cmd);
                    }
                    return true;
                }
                _ => {}
            }
        }

        if key.code == KeyCode::Char('?') && !self.search_active && !self.create_active {
            self.help_active = !self.help_active;
            return true;
        }

        match key.code {
            KeyCode::Char('t') => {
                let _ = self.open_terminal_in_current_dir();
                true
            }
            KeyCode::Char('n') => {
                self.create_active = true;
                self.create_input.clear();
                self.create_is_dir = false;
                true
            }
            KeyCode::Char('N') => {
                self.create_active = true;
                self.create_input.clear();
                self.create_is_dir = true;
                true
            }
            KeyCode::Char('y') => {
                if let Some(p) = self.copy_target() {
                    let s = p.to_string_lossy().into_owned();
                    self.copy_to_clipboard(&s);
                }
                true
            }
            KeyCode::Char('Y') => {
                if let Some(p) = self.copy_target() {
                    let name = p
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| p.to_string_lossy().into_owned());
                    self.copy_to_clipboard(&name);
                }
                true
            }
            KeyCode::Char('[') => {
                if !self.open_files.is_empty() {
                    if let Some(ref current) = self.selected_file {
                        if let Some(idx) = self.open_files.iter().position(|p| p == current) {
                            let prev_idx = if idx == 0 {
                                self.open_files.len() - 1
                            } else {
                                idx - 1
                            };
                            let prev_path = self.open_files[prev_idx].clone();
                            self.select_file(prev_path);
                        }
                    } else {
                        let path = self.open_files[0].clone();
                        self.select_file(path);
                    }
                }
                true
            }
            KeyCode::Char(']') => {
                if !self.open_files.is_empty() {
                    if let Some(ref current) = self.selected_file {
                        if let Some(idx) = self.open_files.iter().position(|p| p == current) {
                            let next_idx = if idx == self.open_files.len() - 1 {
                                0
                            } else {
                                idx + 1
                            };
                            let next_path = self.open_files[next_idx].clone();
                            self.select_file(next_path);
                        }
                    } else {
                        let path = self.open_files[0].clone();
                        self.select_file(path);
                    }
                }
                true
            }
            KeyCode::Tab => {
                self.active_section = match self.active_section {
                    ActiveSection::Workspaces => {
                        let flat_tree_empty = self.view_mode == ViewMode::Tree && self.get_flat_tree().is_empty();
                        let list_empty = self.view_mode == ViewMode::List && self.entries.is_empty();
                        if !flat_tree_empty && !list_empty {
                            ActiveSection::Folders
                        } else {
                            ActiveSection::Viewer
                        }
                    }
                    ActiveSection::Folders => ActiveSection::Viewer,
                    ActiveSection::Viewer => {
                        if !self.config.pinned_workspaces.is_empty() {
                            ActiveSection::Workspaces
                        } else {
                            let flat_tree_empty = self.view_mode == ViewMode::Tree && self.get_flat_tree().is_empty();
                            let list_empty = self.view_mode == ViewMode::List && self.entries.is_empty();
                            if !flat_tree_empty && !list_empty {
                                ActiveSection::Folders
                            } else {
                                ActiveSection::Viewer
                            }
                        }
                    }
                };
                true
            }
            KeyCode::BackTab => { // Shift + Tab
                self.active_section = match self.active_section {
                    ActiveSection::Workspaces => ActiveSection::Viewer,
                    ActiveSection::Folders => {
                        if !self.config.pinned_workspaces.is_empty() {
                            ActiveSection::Workspaces
                        } else {
                            ActiveSection::Viewer
                        }
                    }
                    ActiveSection::Viewer => {
                        let flat_tree_empty = self.view_mode == ViewMode::Tree && self.get_flat_tree().is_empty();
                        let list_empty = self.view_mode == ViewMode::List && self.entries.is_empty();
                        if !flat_tree_empty && !list_empty {
                            ActiveSection::Folders
                        } else if !self.config.pinned_workspaces.is_empty() {
                            ActiveSection::Workspaces
                        } else {
                            ActiveSection::Viewer
                        }
                    }
                };
                true
            }
            KeyCode::Esc => {
                if self.search_query.is_some() {
                    self.search_query = None;
                    self.cached_search_results = None;
                    self.folder_index = 0;
                    self.clamp_folder_index();
                }
                true
            }
            KeyCode::Char('q') => {
                self.quit = true;
                true
            }
            _ => false,
        }
    }


    fn handle_key_workspaces(&mut self, key: event::KeyEvent) -> Result<()> {
        if self.handle_global_keys(key) {
            return Ok(());
        }

        let workspaces = self.get_sorted_workspaces();
        if workspaces.is_empty() {
            if key.code == KeyCode::Char('/') {
                self.search_active = true;
                self.search_input.clear();
            }
            return Ok(());
        }

        match key.code {
            KeyCode::Char('/') => {
                self.search_active = true;
                self.search_input.clear();
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.workspace_index < workspaces.len() - 1 {
                    self.workspace_index += 1;
                } else {
                    let folder_empty = match self.view_mode {
                        ViewMode::List => self.entries.is_empty(),
                        ViewMode::Tree => self.get_flat_tree().is_empty(),
                    };
                    if !folder_empty {
                        self.active_section = ActiveSection::Folders;
                        self.folder_index = 0;
                    }
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if self.workspace_index > 0 {
                    self.workspace_index -= 1;
                }
            }
            KeyCode::Enter => {
                let has_modifier = key.modifiers.contains(KeyModifiers::SUPER)
                    || key.modifiers.contains(KeyModifiers::ALT)
                    || key.modifiers.contains(KeyModifiers::META);
                let item = &workspaces[self.workspace_index];
                let path = PathBuf::from(&item.path);
                if path.exists() {
                    if item.is_dir {
                        self.current_dir = path;
                        self.reload_directory();
                        if let Some(ref q) = self.search_query {
                            let results = self.get_search_results(q);
                            self.cached_search_results = Some(results);
                        }
                        self.active_section = ActiveSection::Folders;
                        self.folder_index = 0;
                        if self.view_mode == ViewMode::Tree {
                            self.expanded_paths.clear();
                        }
                    } else {
                        self.select_file(path);
                        if has_modifier {
                            self.active_section = ActiveSection::Viewer;
                        }
                    }
                    self.clamp_folder_index();
                } else {
                    self.error = Some("Pinned item no longer exists".to_string());
                }
            }
            KeyCode::Char('p') | KeyCode::Char('d') | KeyCode::Char('x') => {
                let removed = workspaces[self.workspace_index].path.clone();
                self.config.pinned_workspaces.retain(|x| x.path != removed);
                let _ = self.config.save();
                let workspaces = self.get_sorted_workspaces();
                if self.workspace_index >= workspaces.len() {
                    self.workspace_index = workspaces.len().saturating_sub(1);
                }
                if workspaces.is_empty() {
                    let folder_empty = match self.view_mode {
                        ViewMode::List => self.entries.is_empty(),
                        ViewMode::Tree => self.get_flat_tree().is_empty(),
                    };
                    if !folder_empty {
                        self.active_section = ActiveSection::Folders;
                        self.folder_index = 0;
                    } else {
                        self.active_section = ActiveSection::Viewer;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_key_folders(&mut self, key: event::KeyEvent) -> Result<()> {
        if self.handle_global_keys(key) {
            return Ok(());
        }

        if let Some(ref results) = self.cached_search_results {
            match key.code {
                KeyCode::Char('/') => {
                    self.search_active = true;
                    self.search_input.clear();
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    let max_idx = results.len().saturating_sub(1);
                    if self.folder_index < max_idx {
                        self.folder_index += 1;
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    if self.folder_index > 0 {
                        self.folder_index -= 1;
                    }
                }
                KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                    let has_modifier = key.modifiers.contains(KeyModifiers::SUPER)
                        || key.modifiers.contains(KeyModifiers::ALT)
                        || key.modifiers.contains(KeyModifiers::META);
                    if !results.is_empty() {
                        let entry = &results[self.folder_index];
                        let path = PathBuf::from(&entry.path);
                        if entry.is_dir {
                            self.current_dir = path;
                            self.reload_directory();
                            self.search_query = None;
                            self.cached_search_results = None;
                            self.folder_index = 0;
                        } else {
                            self.select_file(path);
                            if has_modifier {
                                self.active_section = ActiveSection::Viewer;
                            }
                        }
                    }
                }
                KeyCode::Left | KeyCode::Char('h') | KeyCode::Backspace | KeyCode::Char('u') => {
                    self.search_query = None;
                    self.cached_search_results = None;
                    self.folder_index = 0;
                    self.clamp_folder_index();
                }
                KeyCode::Char('p') => {
                    if !results.is_empty() {
                        let entry = &results[self.folder_index];
                        let path_to_pin = entry.path.clone();
                        let is_dir = entry.is_dir;
                        if let Some(pos) = self.config.pinned_workspaces.iter().position(|x| x.path == path_to_pin) {
                            self.config.pinned_workspaces.remove(pos);
                        } else {
                            self.config.pinned_workspaces.push(PinnedItem {
                                path: path_to_pin,
                                is_dir,
                            });
                        }
                        let _ = self.config.save();
                    }
                }
                KeyCode::Char('e') => {
                    if !results.is_empty() {
                        let entry = &results[self.folder_index];
                        if !entry.is_dir {
                            let path = PathBuf::from(&entry.path);
                            if !is_media_file(&path.to_string_lossy()) {
                                self.select_file(path);
                                return self.edit_current_file();
                            }
                        }
                    }
                }
                KeyCode::Char('o') => {
                    if !results.is_empty() {
                        let entry = &results[self.folder_index];
                        if !entry.is_dir {
                            let _ = open_system_default(&entry.path);
                        }
                    }
                }
                KeyCode::Char('g') => {
                    if !results.is_empty() {
                        let entry = &results[self.folder_index];
                        if !entry.is_dir {
                            let path = entry.path.clone();
                            self.open_gui(&path);
                        }
                    }
                }
                KeyCode::Char('f') => {
                    if !results.is_empty() {
                        let entry = &results[self.folder_index];
                        if !entry.is_dir {
                            let path = PathBuf::from(&entry.path);
                            self.select_file(path);
                            self.active_section = ActiveSection::Viewer;
                            self.fullscreen = FullscreenMode::Margins;
                            self.needs_clear = true;
                        }
                    }
                }
                _ => {}
            }
            return Ok(());
        }

        match key.code {
            KeyCode::Char('/') => {
                self.search_active = true;
                self.search_input.clear();
            }
            KeyCode::Char('v') => {
                // Enter the folder under the cursor (if any) before switching modes
                if let Some(path) = self.focused_path() {
                    if path.is_dir() {
                        self.current_dir = path;
                        self.reload_directory();
                        self.expanded_paths.clear();
                        self.folder_index = 0;
                    }
                }
                self.view_mode = match self.view_mode {
                    ViewMode::List => ViewMode::Tree,
                    ViewMode::Tree => ViewMode::List,
                };
                self.config.view_mode = self.view_mode;
                let _ = self.config.save();
                self.clamp_folder_index();
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let max_idx = match self.view_mode {
                    ViewMode::List => self.entries.len().saturating_sub(1),
                    ViewMode::Tree => self.get_flat_tree().len().saturating_sub(1),
                };
                if self.folder_index < max_idx {
                    self.folder_index += 1;
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if self.folder_index > 0 {
                    self.folder_index -= 1;
                } else {
                    let workspaces = self.get_sorted_workspaces();
                    if !workspaces.is_empty() {
                        self.active_section = ActiveSection::Workspaces;
                        self.workspace_index = workspaces.len() - 1;
                    }
                }
            }
            KeyCode::Enter => {
                let has_modifier = key.modifiers.contains(KeyModifiers::SUPER)
                    || key.modifiers.contains(KeyModifiers::ALT)
                    || key.modifiers.contains(KeyModifiers::META);
                match self.view_mode {
                    ViewMode::List => {
                        if !self.entries.is_empty() {
                            let entry = self.entries[self.folder_index].clone();
                            let path = PathBuf::from(&entry.path);
                            if entry.is_dir {
                                self.current_dir = path;
                                self.reload_directory();
                                self.folder_index = 0;
                            } else {
                                self.select_file(path);
                                if has_modifier {
                                    self.active_section = ActiveSection::Viewer;
                                }
                            }
                        }
                    }
                    ViewMode::Tree => {
                        let flat_tree = self.get_flat_tree();
                        if !flat_tree.is_empty() {
                            let node = &flat_tree[self.folder_index];
                            if node.is_dir {
                                if self.expanded_paths.contains(&node.path) {
                                    self.expanded_paths.remove(&node.path);
                                } else {
                                    self.expanded_paths.insert(node.path.clone());
                                }
                            } else {
                                self.select_file(node.path.clone());
                                if has_modifier {
                                    self.active_section = ActiveSection::Viewer;
                                }
                            }
                        }
                    }
                }
            }
            KeyCode::Right | KeyCode::Char('l') => {
                let has_modifier = key.modifiers.contains(KeyModifiers::SUPER)
                    || key.modifiers.contains(KeyModifiers::ALT)
                    || key.modifiers.contains(KeyModifiers::META);
                match self.view_mode {
                    ViewMode::List => {
                        if !self.entries.is_empty() {
                            let entry = self.entries[self.folder_index].clone();
                            let path = PathBuf::from(&entry.path);
                            if entry.is_dir {
                                self.current_dir = path;
                                self.reload_directory();
                                self.folder_index = 0;
                            } else {
                                self.select_file(path);
                                if has_modifier {
                                    self.active_section = ActiveSection::Viewer;
                                }
                            }
                        }
                    }
                    ViewMode::Tree => {
                        let flat_tree = self.get_flat_tree();
                        if !flat_tree.is_empty() {
                            let node = &flat_tree[self.folder_index];
                            if node.is_dir {
                                if !self.expanded_paths.contains(&node.path) {
                                    self.expanded_paths.insert(node.path.clone());
                                }
                            } else {
                                self.select_file(node.path.clone());
                                if has_modifier {
                                    self.active_section = ActiveSection::Viewer;
                                }
                            }
                        }
                    }
                }
            }
            KeyCode::Left | KeyCode::Char('h') => {
                match self.view_mode {
                    ViewMode::List => self.go_up_directory(),
                    ViewMode::Tree => {
                        let flat_tree = self.get_flat_tree();
                        if flat_tree.is_empty() {
                            self.go_up_directory();
                        } else {
                            let node = flat_tree[self.folder_index].clone();
                            if node.is_dir && self.expanded_paths.contains(&node.path) {
                                // Collapse an expanded directory in place
                                self.expanded_paths.remove(&node.path);
                            } else if let Some(parent_idx) = node
                                .parent_path
                                .as_ref()
                                .and_then(|pp| flat_tree.iter().position(|n| &n.path == pp))
                            {
                                // Jump to the parent node visible within the tree
                                self.folder_index = parent_idx;
                            } else {
                                // Top-level node: leave the tree root and go up a directory
                                self.go_up_directory();
                            }
                        }
                    }
                }
            }
            KeyCode::Char(' ') => {
                if self.view_mode == ViewMode::Tree {
                    let flat_tree = self.get_flat_tree();
                    if !flat_tree.is_empty() {
                        let node = &flat_tree[self.folder_index];
                        if node.is_dir {
                            if self.expanded_paths.contains(&node.path) {
                                self.expanded_paths.remove(&node.path);
                            } else {
                                self.expanded_paths.insert(node.path.clone());
                            }
                        }
                    }
                }
            }
            KeyCode::Backspace | KeyCode::Char('u') => {
                self.go_up_directory();
            }
            KeyCode::Char('p') => {
                let (path_to_pin, is_dir) = match self.view_mode {
                    ViewMode::List => {
                        if !self.entries.is_empty() {
                            let entry = &self.entries[self.folder_index];
                            (entry.path.clone(), entry.is_dir)
                        } else {
                            (self.current_dir.to_string_lossy().into_owned(), true)
                        }
                    }
                    ViewMode::Tree => {
                        let flat_tree = self.get_flat_tree();
                        if !flat_tree.is_empty() {
                            let node = &flat_tree[self.folder_index];
                            (node.path.to_string_lossy().into_owned(), node.is_dir)
                        } else {
                            (self.current_dir.to_string_lossy().into_owned(), true)
                        }
                    }
                };
                
                if let Some(pos) = self.config.pinned_workspaces.iter().position(|x| x.path == path_to_pin) {
                    self.config.pinned_workspaces.remove(pos);
                } else {
                    self.config.pinned_workspaces.push(PinnedItem {
                        path: path_to_pin,
                        is_dir,
                    });
                }
                let _ = self.config.save();
            }
            KeyCode::Char('e') => {
                let node_opt = match self.view_mode {
                    ViewMode::List => {
                        if !self.entries.is_empty() {
                            let entry = &self.entries[self.folder_index];
                            if !entry.is_dir {
                                Some((PathBuf::from(&entry.path), entry.name.clone()))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                    ViewMode::Tree => {
                        let flat_tree = self.get_flat_tree();
                        if !flat_tree.is_empty() {
                            let node = &flat_tree[self.folder_index];
                            if !node.is_dir {
                                Some((node.path.clone(), node.name.clone()))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                };

                if let Some((path, _name)) = node_opt {
                    if !is_media_file(&path.to_string_lossy()) {
                        self.select_file(path);
                        return self.edit_current_file();
                    }
                }
            }
            KeyCode::Char('o') => {
                let path_opt = match self.view_mode {
                    ViewMode::List => {
                        if !self.entries.is_empty() {
                            let entry = &self.entries[self.folder_index];
                            if !entry.is_dir {
                                Some(entry.path.clone())
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                    ViewMode::Tree => {
                        let flat_tree = self.get_flat_tree();
                        if !flat_tree.is_empty() {
                            let node = &flat_tree[self.folder_index];
                            if !node.is_dir {
                                Some(node.path.to_string_lossy().into_owned())
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                };

                if let Some(path) = path_opt {
                    let _ = open_system_default(&path);
                }
            }
            KeyCode::Char('g') => {
                let path_opt = match self.view_mode {
                    ViewMode::List => {
                        if !self.entries.is_empty() {
                            let entry = &self.entries[self.folder_index];
                            if !entry.is_dir {
                                Some(entry.path.clone())
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                    ViewMode::Tree => {
                        let flat_tree = self.get_flat_tree();
                        if !flat_tree.is_empty() {
                            let node = &flat_tree[self.folder_index];
                            if !node.is_dir {
                                Some(node.path.to_string_lossy().into_owned())
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                };

                if let Some(path) = path_opt {
                    self.open_gui(&path);
                }
            }
            KeyCode::Char('f') => {
                let node_opt = match self.view_mode {
                    ViewMode::List => {
                        if !self.entries.is_empty() {
                            let entry = &self.entries[self.folder_index];
                            if !entry.is_dir {
                                Some(PathBuf::from(&entry.path))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                    ViewMode::Tree => {
                        let flat_tree = self.get_flat_tree();
                        if !flat_tree.is_empty() {
                            let node = &flat_tree[self.folder_index];
                            if !node.is_dir {
                                Some(node.path.clone())
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                };

                if let Some(path) = node_opt {
                    self.select_file(path);
                    self.active_section = ActiveSection::Viewer;
                    self.fullscreen = FullscreenMode::Margins;
                    self.needs_clear = true;
                }
            }
            _ => {}
        }
        Ok(())
    }


    fn handle_key_viewer(&mut self, key: event::KeyEvent) -> Result<()> {
        // While a content search has live matches, 'n'/'p' cycle them and
        // Esc ends the search — ahead of those keys' other viewer meanings
        // (global 'n' = new file, Esc = exit fullscreen/quit).
        if self.view_search_query.is_some() {
            match key.code {
                KeyCode::Char('n') => {
                    self.jump_view_search(true);
                    return Ok(());
                }
                KeyCode::Char('p') => {
                    self.jump_view_search(false);
                    return Ok(());
                }
                KeyCode::Esc => {
                    self.clear_view_search();
                    return Ok(());
                }
                _ => {}
            }
        }

        // 'f' cycles Normal -> Margins -> NoMargins -> Normal; Esc always
        // returns straight to Normal. Handle these before the global keys so
        // Esc doesn't quit the app while in a fullscreen reading mode.
        if self.fullscreen != FullscreenMode::Off {
            match key.code {
                KeyCode::Char('f') => {
                    self.fullscreen = self.fullscreen.next();
                    self.needs_clear = true;
                    return Ok(());
                }
                KeyCode::Esc => {
                    self.fullscreen = FullscreenMode::Off;
                    self.needs_clear = true;
                    return Ok(());
                }
                _ => {}
            }
        } else if key.code == KeyCode::Char('f') && self.selected_file.is_some() {
            self.fullscreen = FullscreenMode::Margins;
            self.needs_clear = true;
            return Ok(());
        }

        if self.handle_global_keys(key) {
            return Ok(());
        }

        match key.code {
            KeyCode::Char('?') => self.help_active = !self.help_active,
            KeyCode::Char('/') => {
                if self.file_content.is_some() {
                    self.view_search_active = true;
                    self.view_search_input.clear();
                    self.view_search_matches.clear();
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.scroll_offset = self.scroll_offset.saturating_add(1).min(self.max_scroll());
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.scroll_offset = self.scroll_offset.saturating_sub(1);
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                self.scroll_offset = self.scroll_offset.saturating_add(15).min(self.max_scroll());
            }
            KeyCode::PageUp | KeyCode::Backspace => {
                self.scroll_offset = self.scroll_offset.saturating_sub(15);
            }
            KeyCode::Char('e') => {
                if let Some(ref file_path) = self.selected_file {
                    let path_str = file_path.to_string_lossy();
                    if !is_media_file(&path_str) {
                        return self.edit_current_file();
                    }
                }
            }
            KeyCode::Char('o') | KeyCode::Enter => {
                if let Some(ref file_path) = self.selected_file {
                    let _ = open_system_default(&file_path.to_string_lossy());
                }
            }
            KeyCode::Char('g') => {
                if let Some(file_path) = self.selected_file.clone() {
                    self.open_gui(&file_path.to_string_lossy());
                }
            }
            KeyCode::Char('w') | KeyCode::Char('c') => {
                if let Some(ref file_path) = self.selected_file {
                    let path = file_path.clone();
                    self.close_file(path);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Spawn `$EDITOR` (falling back to vim, then nano) attached to a real
    /// PTY and embed it inline in the viewer pane, instead of leaving the
    /// alternate screen and blocking on a foreground child process. The
    /// session is torn down automatically once the child process exits (see
    /// the `pty_session` exited-check at the top of `draw`).
    pub fn edit_current_file(&mut self) -> Result<()> {
        let file_path = match &self.selected_file {
            Some(p) => p.clone(),
            None => return Ok(()),
        };
        if self.pty_session.is_some() {
            return Ok(());
        }

        let area = self.last_content_area;
        let cols = area.width.saturating_sub(2).max(10);
        let rows = area.height.saturating_sub(2).max(3);

        // Map the wrapped-row scroll position back to a raw source line so
        // the editor opens with the same area in view as the viewer showed.
        // The offset was measured against the width the viewer last drew at,
        // which is not the PTY's width when 'e' is pressed while fullscreen.
        let wrap_width = self.viewer_wrap_width();
        let line_number = self.file_content.as_ref().map(|text| {
            let ridx = rendered_line_for_scroll(text, self.scroll_offset, wrap_width);
            self.line_map.get(ridx).copied().unwrap_or(0) + 1
        });

        let pty_system = NativePtySystem::default();
        let pair = pty_system.openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })?;

        let editor = std::env::var("EDITOR").unwrap_or_else(|_| "nano".to_string());
        let cwd = file_path.parent().map(|p| p.to_path_buf());
        let build_cmd = |program: &str| {
            let mut cmd = CommandBuilder::new(program);
            apply_line_offset(&mut cmd, program, &file_path, line_number);
            if let Some(dir) = &cwd {
                cmd.cwd(dir);
            }
            cmd
        };

        let child = pair
            .slave
            .spawn_command(build_cmd(&editor))
            .or_else(|_| pair.slave.spawn_command(build_cmd("vim")))
            .or_else(|_| pair.slave.spawn_command(build_cmd("nano")));
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                self.error = Some(format!("Failed to launch editor: {}", e));
                return Ok(());
            }
        };
        drop(pair.slave);

        let exited = Arc::new(AtomicBool::new(false));
        {
            let exited = exited.clone();
            std::thread::spawn(move || {
                let _ = child.wait();
                exited.store(true, Ordering::SeqCst);
            });
        }

        let parser = Arc::new(RwLock::new(vt100::Parser::new(rows, cols, 0)));
        let mut reader = pair.master.try_clone_reader()?;
        {
            let parser = parser.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if let Ok(mut p) = parser.write() {
                                p.process(&buf[..n]);
                            }
                        }
                    }
                }
            });
        }

        let writer = pair.master.take_writer()?;

        self.pty_session = Some(PtySession {
            master: pair.master,
            writer,
            parser,
            exited,
            cols,
            rows,
        });
        self.fullscreen = FullscreenMode::Off;
        self.needs_clear = true;

        Ok(())
    }

    /// Forward a key event to the active PTY editor session as raw bytes.
    fn handle_pty_key(&mut self, key: event::KeyEvent) -> Result<()> {
        if key.kind != event::KeyEventKind::Press {
            return Ok(());
        }
        let bytes = pty_input_bytes(key);
        if bytes.is_empty() {
            return Ok(());
        }
        if let Some(session) = self.pty_session.as_mut() {
            let _ = session.writer.write_all(&bytes);
            let _ = session.writer.flush();
        }
        Ok(())
    }

    /// `file_content` with any active content-search matches highlighted
    /// (the current match distinctly from the rest), or a plain clone when
    /// there's no active search. Used by both the normal and fullscreen
    /// viewer renderers.
    /// The largest scroll offset that still shows document content: the
    /// document's total wrapped-row count less one viewport of rows. Every
    /// scroll key clamps to this, so paging down near the end stops with the
    /// last line at the bottom of the pane instead of scrolling the text off
    /// the top into empty space.
    /// The width the viewer text is currently wrapped at. Taken from the
    /// last rendered frame rather than recomputed from the pane layout, so
    /// wrapped-row math stays right in the fullscreen reading modes too —
    /// they wrap at a centered reading width (or the whole terminal), not at
    /// the normal viewer pane's width.
    fn viewer_wrap_width(&self) -> u16 {
        self.last_viewer_inner.width.max(1)
    }

    fn max_scroll(&self) -> usize {
        let mut visible = self.last_viewer_inner.height as usize;
        // The fullscreen search bar is painted over the bottom row, so that
        // row can't be the resting place for the document's last line.
        if self.fullscreen != FullscreenMode::Off
            && (self.view_search_active || self.view_search_query.is_some())
        {
            visible = visible.saturating_sub(1);
        }
        self.last_doc_rows.saturating_sub(visible)
    }

    /// Records the viewer viewport and the document's wrapped height for the
    /// frame being drawn, so `max_scroll` can clamp against what is actually
    /// on screen.
    fn record_viewer_metrics(&mut self, inner: Rect, text: &Text<'static>) {
        self.last_viewer_inner = inner;
        self.last_doc_rows = wrapped_row_offset(text, text.lines.len(), inner.width) as usize;
    }

    fn content_for_display(&self) -> Text<'static> {
        let Some(text) = self.file_content.as_ref() else {
            return Text::default();
        };
        if self.view_search_matches.is_empty() {
            return text.clone();
        }

        let mut by_line: std::collections::HashMap<usize, Vec<(usize, usize, bool)>> = std::collections::HashMap::new();
        for (i, &(line, start, end)) in self.view_search_matches.iter().enumerate() {
            by_line.entry(line).or_default().push((start, end, i == self.view_search_current));
        }

        let match_bg = self.palette.accent_soft;
        let current_bg = self.palette.accent;
        let current_fg = self.palette.bg;

        let lines: Vec<Line<'static>> = text
            .lines
            .iter()
            .enumerate()
            .map(|(idx, line)| match by_line.get(&idx) {
                Some(ranges) => highlight_line(line, ranges, match_bg, current_bg, current_fg),
                None => line.clone(),
            })
            .collect();
        Text::from(lines)
    }

    /// The viewer content area for `rect`, using the same layout math as the
    /// normal (non-fullscreen) render path. Called unconditionally at the
    /// top of `draw` — including while a fullscreen reading mode is active,
    /// which otherwise never touches `last_content_area` — so a PTY editor
    /// opened via 'e' is always sized against the real, current terminal
    /// instead of a stale rect left over from the last normal-layout draw
    /// (e.g. before the terminal was resized while reading fullscreen).
    fn compute_content_area(&self, rect: Rect) -> Rect {
        let main_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(1)])
            .split(rect);

        let pane_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(30), Constraint::Percentage(70)])
            .split(main_chunks[0]);

        if !self.open_files.is_empty() {
            let right_chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(3), Constraint::Min(0)])
                .split(pane_chunks[1]);
            right_chunks[1]
        } else {
            pane_chunks[1]
        }
    }

    pub fn draw(&mut self, f: &mut Frame<'_>) {
        // The PTY's exit is only observed asynchronously by a background
        // thread; poll for it once per frame so we reliably fall back to the
        // normal viewer shortly after the editor process exits.
        if matches!(&self.pty_session, Some(session) if session.exited.load(Ordering::SeqCst)) {
            self.pty_session = None;
            if let Some(path) = self.selected_file.clone() {
                self.select_file(path);
            }
            self.needs_clear = true;
        }

        let rect = f.area();

        // Paint an explicit background for the whole frame so the app looks
        // consistent regardless of the host terminal's own theme, instead of
        // relying on the terminal's default background showing through.
        f.render_widget(
            Block::default().style(Style::default().bg(self.palette.bg)),
            rect,
        );

        let border_active_color = self.palette.border_active;
        let border_inactive_color = self.palette.border_inactive;
        let text_primary_color = self.palette.text_primary;
        let text_secondary_color = self.palette.text_secondary;
        let accent_color = self.palette.accent;
        let accent_soft_color = self.palette.accent_soft;

        self.last_content_area = self.compute_content_area(rect);
        if let Some(session) = self.pty_session.as_mut() {
            session.resize(
                self.last_content_area.width.saturating_sub(2),
                self.last_content_area.height.saturating_sub(2),
            );
        }

        // Fullscreen reading modes: no sidebar, no borders, no status bar — just
        // the file content filling the whole terminal.
        if self.fullscreen != FullscreenMode::Off {
            self.draw_fullscreen(f, rect, text_primary_color, text_secondary_color, accent_color);
            self.render_fullscreen_search_bar(f, rect, text_primary_color, text_secondary_color, accent_color);
            return;
        }

        let main_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(0),
                Constraint::Length(1),
            ])
            .split(rect);

        let pane_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(30),
                Constraint::Percentage(70),
            ])
            .split(main_chunks[0]);

        let sidebar_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Percentage(65),
                Constraint::Percentage(35),
            ])
            .split(pane_chunks[0]);

        // Render Pinned Workspaces
        let workspaces_border_color = if self.active_section == ActiveSection::Workspaces {
            border_active_color
        } else {
            border_inactive_color
        };

        let workspaces = self.get_sorted_workspaces();
        let mut list_items = Vec::new();
        
        for (i, item) in workspaces.iter().enumerate() {
            let path = Path::new(&item.path);
            let name = path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| item.path.clone());

            let is_selected = i == self.workspace_index && self.active_section == ActiveSection::Workspaces;
            
            let style = if is_selected {
                Style::default().bg(accent_color).fg(self.palette.on_accent)
            } else {
                Style::default().fg(text_primary_color)
            };

            let icon = if item.is_dir { "📌 " } else { "📄 " };
            list_items.push(ListItem::new(vec![
                Line::from(vec![
                    Span::styled(icon, Style::default().fg(accent_color)),
                    Span::styled(name, Style::default().add_modifier(Modifier::BOLD)),
                ]),
                Line::from(vec![
                    Span::styled(format!("  {}", item.path), Style::default().fg(text_secondary_color)),
                ]),
            ]).style(style));
        }

        let workspaces_block = Block::default()
            .borders(Borders::ALL)
            .title("📌 Workspaces")
            .border_style(Style::default().fg(workspaces_border_color));

        let workspaces_list = List::new(list_items)
            .block(workspaces_block);
            
        self.workspace_list_state.select(Some(self.workspace_index));
        f.render_stateful_widget(workspaces_list, sidebar_chunks[1], &mut self.workspace_list_state);

        // Render Directory Folders
        let folders_border_color = if self.active_section == ActiveSection::Folders {
            border_active_color
        } else {
            border_inactive_color
        };

        let mut folder_items = Vec::new();
        let path_str = self.current_dir.to_string_lossy().into_owned();
        
        if let Some(ref results) = self.cached_search_results {
            for (i, entry) in results.iter().enumerate() {
                let is_selected = i == self.folder_index && self.active_section == ActiveSection::Folders;
                let is_currently_open = self.selected_file.as_ref()
                    .map(|p| p.to_string_lossy() == entry.path)
                    .unwrap_or(false);

                let style = if is_selected {
                    Style::default().bg(accent_color).fg(self.palette.on_accent)
                } else if is_currently_open {
                    Style::default().bg(self.palette.open_bg).fg(accent_color).add_modifier(Modifier::BOLD)
                } else {
                    let fg = if entry.is_dir || is_markdown_file(&entry.name) || is_media_file(&entry.path) {
                        text_primary_color
                    } else {
                        self.palette.text_dimmed
                    };
                    Style::default().fg(fg)
                };

                let icon = if entry.is_dir {
                    "📁 "
                } else if is_media_file(&entry.path) {
                    if is_video_file(&entry.name) { "🎥 " } else { "🖼️ " }
                } else if is_markdown_file(&entry.name) {
                    "📄 "
                } else {
                    "   "
                };

                let rel_path = Path::new(&entry.path)
                    .strip_prefix(&self.current_dir)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| entry.path.clone());

                folder_items.push(ListItem::new(vec![
                    Line::from(vec![
                        Span::styled(icon, Style::default().fg(text_secondary_color)),
                        Span::styled(entry.name.clone(), Style::default().add_modifier(Modifier::BOLD)),
                    ]),
                    Line::from(vec![
                        Span::styled(format!("  {}", rel_path), Style::default().fg(text_secondary_color)),
                    ]),
                ]).style(style));
            }
            if folder_items.is_empty() {
                folder_items.push(ListItem::new(Line::from(vec![
                    Span::styled("  No results found.", Style::default().fg(self.palette.text_dimmed))
                ])));
            }
        } else {
            match self.view_mode {
                ViewMode::List => {
                for (i, entry) in self.entries.iter().enumerate() {
                    let is_selected = i == self.folder_index && self.active_section == ActiveSection::Folders;
                    let is_currently_open = self.selected_file.as_ref()
                        .map(|p| p.to_string_lossy() == entry.path)
                        .unwrap_or(false);

                    let style = if is_selected {
                        Style::default().bg(accent_color).fg(self.palette.on_accent)
                    } else if is_currently_open {
                        Style::default().bg(self.palette.open_bg).fg(accent_color).add_modifier(Modifier::BOLD)
                    } else {
                        let fg = if entry.is_dir || is_markdown_file(&entry.name) || is_media_file(&entry.path) {
                            text_primary_color
                        } else {
                            self.palette.text_dimmed
                        };
                        Style::default().fg(fg)
                    };

                    let icon = if entry.is_dir {
                        "📁 "
                    } else if is_media_file(&entry.path) {
                        if is_video_file(&entry.name) { "🎥 " } else { "🖼️ " }
                    } else if is_markdown_file(&entry.name) {
                        "📄 "
                    } else {
                        "   "
                    };

                    folder_items.push(ListItem::new(Line::from(vec![
                        Span::styled(icon, Style::default().fg(text_secondary_color)),
                        Span::styled(entry.name.clone(), Style::default()),
                    ])).style(style));
                }
            }
            ViewMode::Tree => {
                let flat_tree = self.get_flat_tree();
                for (i, node) in flat_tree.iter().enumerate() {
                    let is_selected = i == self.folder_index && self.active_section == ActiveSection::Folders;
                    let is_currently_open = self.selected_file.as_ref()
                        .map(|p| p == &node.path)
                        .unwrap_or(false);

                    let style = if is_selected {
                        Style::default().bg(accent_color).fg(self.palette.on_accent)
                    } else if is_currently_open {
                        Style::default().bg(self.palette.open_bg).fg(accent_color).add_modifier(Modifier::BOLD)
                    } else {
                        let fg = if node.is_dir || is_markdown_file(&node.name) || is_media_file(&node.path.to_string_lossy()) {
                            text_primary_color
                        } else {
                            self.palette.text_dimmed
                        };
                        Style::default().fg(fg)
                    };

                    let indent = "  ".repeat(node.depth);
                    let is_expanded = self.expanded_paths.contains(&node.path);
                    
                    let (chevron, icon) = if node.is_dir {
                        let chev = if is_expanded { "▼ " } else { "▶ " };
                        (chev, "📁 ")
                    } else {
                        let name_str = node.name.clone();
                        let path_str = node.path.to_string_lossy();
                        let ic = if is_media_file(&path_str) {
                            if is_video_file(&name_str) { "🎥 " } else { "🖼️ " }
                        } else if is_markdown_file(&name_str) {
                            "📄 "
                        } else {
                            "   "
                        };
                        ("  ", ic)
                    };

                    folder_items.push(ListItem::new(Line::from(vec![
                        Span::raw(indent),
                        Span::styled(chevron, Style::default().fg(text_secondary_color)),
                        Span::styled(icon, Style::default().fg(text_secondary_color)),
                        Span::styled(node.name.clone(), Style::default()),
                    ])).style(style));
                }
            }
        }
        }

        let folders_title = if let Some(ref query) = self.search_query {
            format!("🔍 Search: \"{}\" in {}", query, path_str)
        } else {
            let mode_str = match self.view_mode {
                ViewMode::List => "List",
                ViewMode::Tree => "Tree",
            };
            format!("📁 Folders ({}) ( 'v' mode ): {}", mode_str, path_str)
        };

        let folders_block = Block::default()
            .borders(Borders::ALL)
            .title(folders_title)
            .border_style(Style::default().fg(folders_border_color));

        let folders_list = List::new(folder_items)
            .block(folders_block);

        self.folder_list_state.select(Some(self.folder_index));
        f.render_stateful_widget(folders_list, sidebar_chunks[0], &mut self.folder_list_state);

        // Render Tabs and Content area
        let content_area = if !self.open_files.is_empty() {
            let right_chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(3),
                    Constraint::Min(0),
                ])
                .split(pane_chunks[1]);
            
            // Draw tabs in right_chunks[0]
            let mut tab_spans = Vec::new();
            for (i, path) in self.open_files.iter().enumerate() {
                let name = path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.to_string_lossy().into_owned());
                
                let is_active = self.selected_file.as_ref() == Some(path);
                
                if i > 0 {
                    tab_spans.push(Span::styled(" │ ", Style::default().fg(border_inactive_color)));
                }

                if is_active {
                    tab_spans.push(Span::styled(
                        format!(" ◉ {} ", name),
                        Style::default().bg(accent_soft_color).fg(text_primary_color).add_modifier(Modifier::BOLD)
                    ));
                } else {
                    tab_spans.push(Span::styled(
                        format!(" ○ {} ", name),
                        Style::default().fg(text_secondary_color)
                    ));
                }
            }

            let tabs_block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(border_inactive_color))
                .title(Span::styled("📂 Open Tabs ( [ / ] cycle, w/c close )", Style::default().fg(accent_color).add_modifier(Modifier::BOLD)));
            
            let tabs_paragraph = Paragraph::new(Line::from(tab_spans))
                .block(tabs_block);
            f.render_widget(tabs_paragraph, right_chunks[0]);

            right_chunks[1]
        } else {
            pane_chunks[1]
        };

        // Render Content Viewer
        let viewer_border_color = if self.active_section == ActiveSection::Viewer {
            border_active_color
        } else {
            border_inactive_color
        };

        let viewer_block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(viewer_border_color));

        let viewer_inner_width = content_area.width.saturating_sub(2);
        if viewer_inner_width != self.image_layout_width && self.selected_file.is_some() {
            self.image_layout_width = viewer_inner_width;
            self.relayout_inline_images();
        }

        if let Some(session) = self.pty_session.as_ref() {
            let title = self
                .selected_file
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let editing_block = viewer_block.title(format!("✏️  Editing: {} (quit the editor to return)", title));
            if let Ok(parser) = session.parser.read() {
                let pseudo_term = PseudoTerminal::new(parser.screen()).block(editing_block);
                f.render_widget(pseudo_term, content_area);
            }
        } else if let Some(ref file_path) = self.selected_file {
            let path_str = file_path.to_string_lossy();
            let title = file_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            
            let viewer_block = viewer_block.title(format!("📄 Viewer: {} ({})", title, path_str));

            if is_media_file(&path_str) {
                let is_video = is_video_file(&title);
                if !is_video && self.image_protocol.is_some() {
                    let inner = viewer_block.inner(content_area);
                    f.render_widget(viewer_block, content_area);
                    if !self.suppress_images_this_frame {
                        if let Some(protocol) = self.image_protocol.as_mut() {
                            f.render_stateful_widget(StatefulImage::new().resize(Resize::Fit(None)), inner, protocol);
                        }
                    }
                } else {
                    let media_type = if is_video { "Video" } else { "Image" };
                    let media_lines = vec![
                        Line::from(""),
                        Line::from(vec![
                            Span::styled(format!("  🎞️ Media File: {}", title), Style::default().add_modifier(Modifier::BOLD).fg(self.palette.code))
                        ]),
                        Line::from(vec![
                            Span::styled(format!("  Type: {}", media_type), Style::default().fg(text_secondary_color))
                        ]),
                        Line::from(vec![
                            Span::styled(format!("  Location: {}", path_str), Style::default().fg(text_secondary_color))
                        ]),
                        Line::from(""),
                        Line::from(vec![
                            Span::styled("  Press ", Style::default().fg(text_secondary_color)),
                            Span::styled("Enter", Style::default().add_modifier(Modifier::BOLD).fg(accent_color)),
                            Span::styled(" or ", Style::default().fg(text_secondary_color)),
                            Span::styled("o", Style::default().add_modifier(Modifier::BOLD).fg(accent_color)),
                            Span::styled(" to open this media file in your system default GUI application.", Style::default().fg(text_secondary_color)),
                        ]),
                        Line::from(""),
                    ];
                    let paragraph = Paragraph::new(media_lines)
                        .block(viewer_block);
                    f.render_widget(paragraph, content_area);
                }
            } else if self.file_content.is_some() {
                let inner = viewer_block.inner(content_area);
                let text = self.content_for_display();
                self.record_viewer_metrics(inner, &text);
                let paragraph = Paragraph::new(text.clone())
                    .block(viewer_block)
                    .scroll((self.scroll_offset as u16, 0))
                    .wrap(Wrap { trim: false });
                f.render_widget(paragraph, content_area);
                self.render_inline_images(f, &text, inner);
                self.render_hyperlinks(f, &text, inner);
            } else {
                let paragraph = Paragraph::new(vec![Line::from("  No content loaded.")])
                    .block(viewer_block);
                f.render_widget(paragraph, content_area);
            }
        } else if self.help_active || self.gui_missing_active {
            // A notice will be overlaid below; keep a plain backdrop so we don't
            // show the welcome text twice.
            f.render_widget(viewer_block, content_area);
        } else {
            let viewer_block = viewer_block.title("📄 Welcome");

            let landing_text = self.get_welcome_text(accent_color, border_inactive_color, text_primary_color, text_secondary_color);
            let paragraph = Paragraph::new(landing_text)
                .block(viewer_block);
            f.render_widget(paragraph, content_area);
        }

        // Overlay notices (help, GUI-missing) as a distinct floating panel on
        // top of whatever is in the viewer, so they don't look like files.
        if self.gui_missing_active {
            self.render_notice(
                f,
                content_area,
                "🖥️  MarkDown Commander GUI not installed",
                self.get_gui_missing_text(accent_color, text_primary_color, text_secondary_color),
            );
        } else if self.help_active {
            self.render_notice(
                f,
                content_area,
                "❔ Help & Keyboard Shortcuts",
                self.get_welcome_text(accent_color, border_inactive_color, text_primary_color, text_secondary_color),
            );
        }

        // Render Help/Status Bar at bottom
        let help_bg = self.palette.code_bg;
        let help_fg = text_primary_color;
        let key_color = accent_color;

        if self.create_active {
            let (label, hint) = if self.create_is_dir {
                (" 📁 New folder: ", "  (Enter to create, Esc to cancel)")
            } else {
                (" 📝 New file: ", "  (Enter to create & edit, Esc to cancel)")
            };
            let create_line = Line::from(vec![
                Span::styled(label, Style::default().fg(accent_color).add_modifier(Modifier::BOLD)),
                Span::styled(self.create_input.clone(), Style::default().fg(text_primary_color)),
                Span::styled("█", Style::default().fg(accent_color)),
                Span::styled(hint, Style::default().fg(text_secondary_color)),
            ]);
            let help_paragraph = Paragraph::new(create_line).style(Style::default().bg(help_bg));
            f.render_widget(help_paragraph, main_chunks[1]);
        } else if self.search_active {
            let search_line = Line::from(vec![
                Span::styled(" 🔍 Search: ", Style::default().fg(accent_color).add_modifier(Modifier::BOLD)),
                Span::styled(self.search_input.clone(), Style::default().fg(text_primary_color)),
                Span::styled("█", Style::default().fg(accent_color)),
                Span::styled("  (Enter to search, Esc to cancel)", Style::default().fg(text_secondary_color)),
            ]);
            let help_paragraph = Paragraph::new(search_line).style(Style::default().bg(help_bg));
            f.render_widget(help_paragraph, main_chunks[1]);
        } else if self.view_search_active {
            let search_line = Line::from(vec![
                Span::styled(" 🔍 Find in file: ", Style::default().fg(accent_color).add_modifier(Modifier::BOLD)),
                Span::styled(self.view_search_input.clone(), Style::default().fg(text_primary_color)),
                Span::styled("█", Style::default().fg(accent_color)),
                Span::styled("  (Enter to search, Esc to cancel)", Style::default().fg(text_secondary_color)),
            ]);
            let help_paragraph = Paragraph::new(search_line).style(Style::default().bg(help_bg));
            f.render_widget(help_paragraph, main_chunks[1]);
        } else if let Some(ref msg) = self.status_message {
            let msg_span = Span::styled(format!("  ✅ {} ", msg), Style::default().bg(help_bg).fg(accent_color).add_modifier(Modifier::BOLD));
            f.render_widget(Paragraph::new(Line::from(vec![msg_span])).style(Style::default().bg(help_bg)), main_chunks[1]);
        } else if let Some(ref err) = self.error {
            let error_span = Span::styled(format!("  ⚠️ Error: {} ", err), Style::default().bg(self.palette.error_bg).fg(self.palette.on_accent).add_modifier(Modifier::BOLD));
            f.render_widget(Paragraph::new(Line::from(vec![error_span])).style(Style::default().bg(help_bg)), main_chunks[1]);
        } else if let Some(ref query) = self.view_search_query {
            let count = self.view_search_matches.len();
            let position_span = if count > 0 {
                Span::styled(format!(" {}/{} ", self.view_search_current + 1, count), Style::default().fg(text_primary_color))
            } else {
                Span::styled(" 0 matches ", Style::default().fg(text_secondary_color))
            };
            let search_line = Line::from(vec![
                Span::styled(" 🔍 ", Style::default().fg(accent_color).add_modifier(Modifier::BOLD)),
                Span::styled(format!("\"{}\"", query), Style::default().fg(text_primary_color).add_modifier(Modifier::BOLD)),
                position_span,
                Span::styled("|", Style::default().fg(help_fg)),
                Span::styled(" n/p", Style::default().fg(key_color).add_modifier(Modifier::BOLD)),
                Span::styled(" next/prev |", Style::default().fg(help_fg)),
                Span::styled(" Esc", Style::default().fg(key_color).add_modifier(Modifier::BOLD)),
                Span::styled(" end search", Style::default().fg(help_fg)),
            ]);
            let help_paragraph = Paragraph::new(search_line).style(Style::default().bg(help_bg));
            f.render_widget(help_paragraph, main_chunks[1]);
        } else {
            let help_spans = vec![
                Span::styled(" Tab", Style::default().fg(key_color).add_modifier(Modifier::BOLD)),
                Span::styled(" Focus |", Style::default().fg(help_fg)),
                Span::styled(" [ / ] / Ctrl-1..9", Style::default().fg(key_color).add_modifier(Modifier::BOLD)),
                Span::styled(" Tabs |", Style::default().fg(help_fg)),
                Span::styled(" Ctrl-Shift-1..9", Style::default().fg(key_color).add_modifier(Modifier::BOLD)),
                Span::styled(" Workspaces |", Style::default().fg(help_fg)),
                Span::styled(" t", Style::default().fg(key_color).add_modifier(Modifier::BOLD)),
                Span::styled(" Term |", Style::default().fg(help_fg)),
                Span::styled(" n/N", Style::default().fg(key_color).add_modifier(Modifier::BOLD)),
                Span::styled(" New file/folder |", Style::default().fg(help_fg)),
                Span::styled(" y/Y", Style::default().fg(key_color).add_modifier(Modifier::BOLD)),
                Span::styled(" Copy path/name |", Style::default().fg(help_fg)),
                Span::styled(" Enter", Style::default().fg(key_color).add_modifier(Modifier::BOLD)),
                Span::styled(" Open/Expand |", Style::default().fg(help_fg)),
                Span::styled(" Backspace/u", Style::default().fg(key_color).add_modifier(Modifier::BOLD)),
                Span::styled(" Up |", Style::default().fg(help_fg)),
                Span::styled(" p", Style::default().fg(key_color).add_modifier(Modifier::BOLD)),
                Span::styled(" Pin |", Style::default().fg(help_fg)),
                Span::styled(" v", Style::default().fg(key_color).add_modifier(Modifier::BOLD)),
                Span::styled(" ViewMode |", Style::default().fg(help_fg)),
                Span::styled(" e", Style::default().fg(key_color).add_modifier(Modifier::BOLD)),
                Span::styled(" Edit |", Style::default().fg(help_fg)),
                Span::styled(" o", Style::default().fg(key_color).add_modifier(Modifier::BOLD)),
                Span::styled(" Open Ext |", Style::default().fg(help_fg)),
                Span::styled(" g", Style::default().fg(key_color).add_modifier(Modifier::BOLD)),
                Span::styled(" Open GUI |", Style::default().fg(help_fg)),
                Span::styled(" q", Style::default().fg(key_color).add_modifier(Modifier::BOLD)),
                Span::styled(" Quit", Style::default().fg(help_fg)),
            ];
            let help_line = Line::from(help_spans);
            let help_paragraph = Paragraph::new(help_line).style(Style::default().bg(help_bg));
            f.render_widget(help_paragraph, main_chunks[1]);
        }
    }

    /// Overlays any inline images from `image_blocks` that overlap `inner`'s
    /// visible rows for the current scroll position, using `SlicedImage` so
    /// a partially-scrolled image is cropped to just its visible rows
    /// (rather than being resized-to-fit and looking squished).
    fn render_inline_images(&mut self, f: &mut Frame<'_>, text: &Text<'static>, inner: Rect) {
        if self.suppress_images_this_frame || self.image_blocks.is_empty() || inner.width == 0 || inner.height == 0 {
            return;
        }
        let wrap_width = inner.width;
        let scroll = self.scroll_offset as u16;
        for img in self.image_blocks.iter() {
            let Some(protocol) = img.protocol.as_ref() else { continue };
            let top = wrapped_row_offset(text, img.line, wrap_width) as i32 - scroll as i32;
            let bottom = top + img.rows as i32;
            if bottom <= 0 || top >= inner.height as i32 {
                continue;
            }
            let top = top.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            let position = SignedPosition::from((0, top));
            f.render_widget(SlicedImage::new(protocol, position), inner);
        }
    }

    /// In full-width fullscreen mode (`FullscreenMode::NoMargins`), replaces
    /// each link span's rendered text with its full `[text](url)` markdown
    /// source instead of just the label, so the raw syntax is visible and
    /// easy to copy-paste — that mode is for seeing everything, unlike the
    /// narrower `Margins` mode which stays optimized for reading. The span
    /// keeps its link style, and `render_hyperlinks` (called afterwards
    /// with this same `text`) still makes the whole thing clickable.
    fn expand_links_to_raw_markdown(&self, text: &mut Text<'static>) {
        for link in &self.links {
            // `link.span` indexes the spans of the *unhighlighted* line;
            // search highlighting splits a matched span into up to three, so
            // on a line carrying a match that index points at the wrong span
            // and expanding it would corrupt the line. Leave those lines
            // rendered as-is — the match stays highlighted and correct.
            if self.view_search_matches.iter().any(|&(line, _, _)| line == link.line) {
                continue;
            }
            if let Some(span) = text.lines.get_mut(link.line).and_then(|l| l.spans.get_mut(link.span)) {
                span.content = format!("[{}]({})", link.text, link.url).into();
            }
        }
    }

    /// Makes rendered `[text](url)` links clickable in terminals that
    /// support OSC 8 hyperlinks, by wrapping their on-screen cells with the
    /// open/close escape sequence directly in the buffer.
    ///
    /// Ratatui's normal `Span`/`Paragraph` path can't carry this: `Buffer`
    /// strips any grapheme containing a control character when writing
    /// styled text (see `Buffer::set_stringn`), and it doesn't expose where
    /// an inline span ends up after word-wrap. Instead this runs *after*
    /// the paragraph has already been rendered — the same technique
    /// `ratatui-image` uses elsewhere in this file for graphics protocols —
    /// scanning the already-wrapped buffer for cells carrying the distinct
    /// link style (`accent` + `UNDERLINED`, not used for anything else) and
    /// splicing the escape sequence onto the first/last cell of each
    /// contiguous run via `Cell::set_symbol`, which bypasses that filter.
    ///
    /// Runs are matched against `self.links` by document order and
    /// character count rather than exact text, so a link label that itself
    /// gets word-wrapped across two rows still becomes two independently
    /// clickable runs pointing at the same URL, instead of needing wrap
    /// positions to be predicted ahead of rendering.
    fn render_hyperlinks(&self, f: &mut Frame<'_>, text: &Text<'static>, inner: Rect) {
        if self.links.is_empty() || inner.width == 0 || inner.height == 0 {
            return;
        }
        let wrap_width = inner.width;
        let scroll = self.scroll_offset as i32;

        let visible: Vec<&crate::markdown::LinkRef> = self
            .links
            .iter()
            .filter(|link| {
                let top = wrapped_row_offset(text, link.line, wrap_width) as i32 - scroll;
                let bottom = wrapped_row_offset(text, link.line + 1, wrap_width) as i32 - scroll;
                bottom > 0 && top < inner.height as i32
            })
            .collect();
        if visible.is_empty() {
            return;
        }

        let link_fg = self.palette.accent;
        let buf = f.buffer_mut();

        // Pass 1: find contiguous runs of link-styled cells, top-to-bottom
        // then left-to-right — the same reading order `visible` is in.
        let mut runs: Vec<(u16, u16, u16)> = Vec::new();
        for y in inner.y..inner.y + inner.height {
            let mut run_start: Option<u16> = None;
            for x in inner.x..inner.x + inner.width {
                let is_link = buf
                    .cell((x, y))
                    .is_some_and(|c| c.fg == link_fg && c.modifier.contains(Modifier::UNDERLINED));
                match (is_link, run_start) {
                    (true, None) => run_start = Some(x),
                    (false, Some(s)) => {
                        runs.push((y, s, x - 1));
                        run_start = None;
                    }
                    _ => {}
                }
            }
            if let Some(s) = run_start {
                runs.push((y, s, inner.x + inner.width - 1));
            }
        }
        if runs.is_empty() {
            return;
        }

        // Pass 2: consume the runs against `visible` in lockstep, splicing
        // the OSC 8 open sequence onto the first cell of each run and the
        // close sequence onto the last.
        // Forces the diff/draw pass to treat these cells as occupying a
        // single terminal column despite their symbol now containing dozens
        // of literal URL bytes — otherwise it reads that string's naive
        // unicode-width as the cell's on-screen width and skips that many
        // subsequent cells as "covered", corrupting everything after the
        // link. Same fix `ratatui-image` applies to its own escape-sequence
        // cells (see `protocol::UNIT_WIDTH`).
        let unit_width = CellDiffOption::ForcedWidth(std::num::NonZeroU16::new(1).unwrap());

        // In full-width fullscreen mode `expand_links_to_raw_markdown` has
        // already swapped each link span's rendered text for its full
        // `[text](url)` source, so the on-screen run is that much longer —
        // match runs against that length instead of just the label's.
        let raw_mode = self.fullscreen == FullscreenMode::NoMargins;
        let display_len = |link: &crate::markdown::LinkRef| -> usize {
            if raw_mode {
                format!("[{}]({})", link.text, link.url).chars().count().max(1)
            } else {
                link.text.chars().count().max(1)
            }
        };

        let mut links_iter = visible.into_iter();
        let Some(mut current) = links_iter.next() else { return };
        let mut remaining = display_len(current);

        for (y, start_x, end_x) in runs {
            let run_len = (end_x - start_x + 1) as usize;
            if let Some(cell) = buf.cell_mut((start_x, y)) {
                let opened = format!("\x1b]8;;{}\x1b\\{}", current.url, cell.symbol());
                cell.set_symbol(&opened).set_diff_option(unit_width);
            }
            if let Some(cell) = buf.cell_mut((end_x, y)) {
                let closed = format!("{}\x1b]8;;\x1b\\", cell.symbol());
                cell.set_symbol(&closed).set_diff_option(unit_width);
            }

            remaining = remaining.saturating_sub(run_len);
            if remaining == 0 {
                match links_iter.next() {
                    Some(next) => {
                        current = next;
                        remaining = display_len(current);
                    }
                    None => break,
                }
            }
        }
    }

    /// Render the currently selected file's content across the entire terminal
    /// with no sidebar, borders or status bar (see the `f` key in the viewer).
    /// The fullscreen reading modes drop the status bar, which is where a
    /// content search normally echoes what you're typing and how many
    /// matches it found — without it, '/' looks like it does nothing. Draw
    /// that same line, vim-style, over the bottom row of the terminal
    /// whenever a search is being typed or is live.
    fn render_fullscreen_search_bar(
        &self,
        f: &mut Frame<'_>,
        area: Rect,
        text_primary_color: Color,
        text_secondary_color: Color,
        accent_color: Color,
    ) {
        if area.height == 0 || area.width == 0 {
            return;
        }
        let line = if self.view_search_active {
            Line::from(vec![
                Span::styled(" 🔍 Find in file: ", Style::default().fg(accent_color).add_modifier(Modifier::BOLD)),
                Span::styled(self.view_search_input.clone(), Style::default().fg(text_primary_color)),
                Span::styled("█", Style::default().fg(accent_color)),
                Span::styled("  (Enter to search, Esc to cancel)", Style::default().fg(text_secondary_color)),
            ])
        } else if let Some(ref query) = self.view_search_query {
            let count = self.view_search_matches.len();
            let position_span = if count > 0 {
                Span::styled(format!(" {}/{} ", self.view_search_current + 1, count), Style::default().fg(text_primary_color))
            } else {
                Span::styled(" 0 matches ", Style::default().fg(text_secondary_color))
            };
            Line::from(vec![
                Span::styled(" 🔍 ", Style::default().fg(accent_color).add_modifier(Modifier::BOLD)),
                Span::styled(format!("\"{}\"", query), Style::default().fg(text_primary_color).add_modifier(Modifier::BOLD)),
                position_span,
                Span::styled("|", Style::default().fg(text_primary_color)),
                Span::styled(" n/p", Style::default().fg(accent_color).add_modifier(Modifier::BOLD)),
                Span::styled(" next/prev |", Style::default().fg(text_primary_color)),
                Span::styled(" Esc", Style::default().fg(accent_color).add_modifier(Modifier::BOLD)),
                Span::styled(" end search", Style::default().fg(text_primary_color)),
            ])
        } else {
            return;
        };
        let row = Rect::new(area.x, area.y + area.height - 1, area.width, 1);
        f.render_widget(
            Paragraph::new(line).style(Style::default().bg(self.palette.code_bg)),
            row,
        );
    }

    fn draw_fullscreen(
        &mut self,
        f: &mut Frame<'_>,
        area: ratatui::layout::Rect,
        text_primary_color: Color,
        text_secondary_color: Color,
        accent_color: Color,
    ) {
        // Margins mode: cap the content to a comfortable reading width and
        // center it in the terminal, with a small padding for breathing room.
        // NoMargins mode: use the full terminal, no padding — text wraps only
        // where the terminal itself forces a line break.
        const READING_WIDTH: u16 = 100;
        let (area, block) = if self.fullscreen == FullscreenMode::Margins {
            let content_width = area.width.min(READING_WIDTH);
            let margin_x = area.width.saturating_sub(content_width) / 2;
            let centered = Rect::new(area.x + margin_x, area.y, content_width, area.height);
            (centered, Block::default().padding(Padding::new(2, 2, 1, 0)))
        } else {
            (area, Block::default().padding(Padding::new(0, 0, 0, 0)))
        };

        let path_str = self
            .selected_file
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let title = self
            .selected_file
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();

        if is_media_file(&path_str) {
            let is_video = is_video_file(&title);
            if !is_video && self.image_protocol.is_some() {
                if !self.suppress_images_this_frame {
                    let inner = block.inner(area);
                    if let Some(protocol) = self.image_protocol.as_mut() {
                        f.render_stateful_widget(StatefulImage::new().resize(Resize::Fit(None)), inner, protocol);
                    }
                }
                return;
            }
            let media_type = if is_video { "Video" } else { "Image" };
            let media_lines = vec![
                Line::from(""),
                Line::from(vec![Span::styled(
                    format!("🎞️ Media File: {}", title),
                    Style::default().add_modifier(Modifier::BOLD).fg(self.palette.code),
                )]),
                Line::from(vec![Span::styled(
                    format!("Type: {}", media_type),
                    Style::default().fg(text_secondary_color),
                )]),
                Line::from(vec![Span::styled(
                    format!("Location: {}", path_str),
                    Style::default().fg(text_secondary_color),
                )]),
                Line::from(""),
                Line::from(vec![
                    Span::styled("Press ", Style::default().fg(text_secondary_color)),
                    Span::styled("f", Style::default().add_modifier(Modifier::BOLD).fg(accent_color)),
                    Span::styled(" to cycle reading modes, ", Style::default().fg(text_secondary_color)),
                    Span::styled("Esc", Style::default().add_modifier(Modifier::BOLD).fg(accent_color)),
                    Span::styled(" to exit fullscreen.", Style::default().fg(text_secondary_color)),
                ]),
            ];
            f.render_widget(Paragraph::new(media_lines).block(block), area);
        } else if self.file_content.is_some() {
            let inner = block.inner(area);
            let mut text = self.content_for_display();
            if self.fullscreen == FullscreenMode::NoMargins {
                self.expand_links_to_raw_markdown(&mut text);
            }
            self.record_viewer_metrics(inner, &text);
            let paragraph = Paragraph::new(text.clone())
                .block(block)
                .scroll((self.scroll_offset as u16, 0))
                .wrap(Wrap { trim: false });
            f.render_widget(paragraph, area);
            self.render_inline_images(f, &text, inner);
            self.render_hyperlinks(f, &text, inner);
        } else {
            let paragraph = Paragraph::new(vec![Line::from(Span::styled(
                "No content loaded.",
                Style::default().fg(text_primary_color),
            ))])
            .block(block);
            f.render_widget(paragraph, area);
        }
    }

    /// Render a "notice" (help, GUI-missing, …) as a centered floating panel,
    /// styled distinctly from the file viewer: a double-lined accent border and
    /// a filled background, drawn on top of the current viewer content.
    fn render_notice(&self, f: &mut Frame<'_>, area: Rect, title: &str, lines: Vec<Line<'static>>) {
        let accent = self.palette.accent;
        let bg = self.palette.code_bg;

        // Size the box to its content, capped to the available area.
        let content_h = lines.len() as u16 + 4; // borders + vertical padding
        let box_h = content_h.min(area.height).max(3);
        let box_w = ((area.width * 8) / 10).clamp(20, 84).min(area.width);
        let x = area.x + area.width.saturating_sub(box_w) / 2;
        let y = area.y + area.height.saturating_sub(box_h) / 2;
        let popup = Rect::new(x, y, box_w, box_h);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Double)
            .border_style(Style::default().fg(accent).add_modifier(Modifier::BOLD))
            .title(Span::styled(
                format!(" {} ", title),
                Style::default().fg(accent).add_modifier(Modifier::BOLD),
            ))
            .style(Style::default().bg(bg))
            .padding(Padding::symmetric(2, 1));

        f.render_widget(Clear, popup);
        f.render_widget(
            Paragraph::new(lines).block(block).wrap(Wrap { trim: false }),
            popup,
        );
    }

    /// Info panel shown when the user presses `g` but the MarkDown Commander
    /// desktop app isn't installed: points at the GitHub releases page and
    /// summarises how to install per platform.
    pub fn get_gui_missing_text(&self, accent_color: Color, text_primary_color: Color, text_secondary_color: Color) -> Vec<Line<'static>> {
        let bold = Style::default().fg(text_primary_color).add_modifier(Modifier::BOLD);
        let body = Style::default().fg(text_secondary_color);
        let key = Style::default().fg(accent_color).add_modifier(Modifier::BOLD);
        vec![
            Line::from(""),
            Line::from(vec![
                Span::styled("  The MarkDown Commander desktop (GUI) app doesn't appear to be installed.", bold),
            ]),
            Line::from(vec![
                Span::styled("  The ", body),
                Span::styled("g", key),
                Span::styled(" shortcut opens the selected file in that app.", body),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled("  Download the latest release from:", body),
            ]),
            Line::from(vec![
                Span::styled("    https://github.com/apstrand/mdcmd/releases", key),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled("  Install:", bold),
            ]),
            Line::from(vec![
                Span::styled("    • macOS:   ", key),
                Span::styled("open the .dmg and drag \"MarkDown Commander\" to /Applications", body),
            ]),
            Line::from(vec![
                Span::styled("    • Windows: ", key),
                Span::styled("run the .msi / .exe installer", body),
            ]),
            Line::from(vec![
                Span::styled("    • Linux:   ", key),
                Span::styled("install the .AppImage/.deb, or run `cargo install mdcmd`", body),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled("  Press any key to dismiss.", body),
            ]),
        ]
    }

    pub fn get_welcome_text(&self, accent_color: Color, border_inactive_color: Color, text_primary_color: Color, text_secondary_color: Color) -> Vec<Line<'static>> {
        vec![
            Line::from(""),
            Line::from(vec![
                Span::styled("    MarkDown Commander (mdc) TUI", Style::default().fg(accent_color).add_modifier(Modifier::BOLD))
            ]),
            Line::from(vec![
                Span::styled("    ──────────────────────", Style::default().fg(border_inactive_color))
            ]),
            Line::from(vec![
                Span::styled(
                    {
                        let dirty = match env!("GIT_DIRTY") {
                            "dirty" => "-dirty",
                            _ => "",
                        };
                        format!(
                            "    v{}  ·  commit {}{}, {}  ·  built {}",
                            env!("CARGO_PKG_VERSION"),
                            env!("GIT_HASH"),
                            dirty,
                            env!("GIT_COMMIT_DATE"),
                            env!("BUILD_DATE"),
                        )
                    },
                    Style::default().fg(text_secondary_color),
                )
            ]),
        ]
        .into_iter()
        .chain(self.install_info_lines(accent_color, text_primary_color, text_secondary_color))
        .chain(vec![
            Line::from(""),
            Line::from(vec![
                Span::styled("    No File Open.", Style::default().fg(text_primary_color).add_modifier(Modifier::BOLD))
            ]),
            Line::from("    Select a Markdown (.md) or Media file from the folders list to view it."),
            Line::from(""),
            Line::from(vec![
                Span::styled("    Keybindings:", Style::default().add_modifier(Modifier::BOLD).fg(self.palette.code))
            ]),
            Line::from(vec![
                Span::styled("    ?               : ", Style::default().fg(text_secondary_color)),
                Span::styled("Toggle this help screen", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    Tab / Shift-Tab : ", Style::default().fg(text_secondary_color)),
                Span::styled("Cycle focus between panels", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    [ / ]           : ", Style::default().fg(text_secondary_color)),
                Span::styled("Cycle active tabs", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    Ctrl-1..9       : ", Style::default().fg(text_secondary_color)),
                Span::styled("Switch active file tabs (1-9)", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    Ctrl-Shift-1..9 : ", Style::default().fg(text_secondary_color)),
                Span::styled("Activate pinned workspace item (1-9)", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    w / c           : ", Style::default().fg(text_secondary_color)),
                Span::styled("Close active file/tab (Viewer)", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    t               : ", Style::default().fg(text_secondary_color)),
                Span::styled("Open terminal in current directory", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    n / N           : ", Style::default().fg(text_secondary_color)),
                Span::styled("Create a new file / folder in current directory", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    y / Y           : ", Style::default().fg(text_secondary_color)),
                Span::styled("Copy selected file path / name to clipboard", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    j / k / Arrows  : ", Style::default().fg(text_secondary_color)),
                Span::styled("Navigate lists and scroll viewer", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    Enter           : ", Style::default().fg(text_secondary_color)),
                Span::styled("Navigate folder / Expand node / Open file", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    Cmd/Alt-Enter   : ", Style::default().fg(text_secondary_color)),
                Span::styled("Open and focus file", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    Backspace / u   : ", Style::default().fg(text_secondary_color)),
                Span::styled("Navigate to parent directory", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    p               : ", Style::default().fg(text_secondary_color)),
                Span::styled("Pin/Unpin current folder/file to Workspaces", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    /               : ", Style::default().fg(text_secondary_color)),
                Span::styled("Search current folder (Folders) / Find in file (Viewer)", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    n / p           : ", Style::default().fg(text_secondary_color)),
                Span::styled("Next / previous match, after a Viewer find (Viewer)", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    e               : ", Style::default().fg(text_secondary_color)),
                Span::styled("Edit current Markdown file (opens external editor)", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    o               : ", Style::default().fg(text_secondary_color)),
                Span::styled("Open file in external default application", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    g               : ", Style::default().fg(text_secondary_color)),
                Span::styled("Open file in MarkDown Commander GUI", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    v               : ", Style::default().fg(text_secondary_color)),
                Span::styled("Toggle Folder view mode (List/Tree)", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    f               : ", Style::default().fg(text_secondary_color)),
                Span::styled("Cycle fullscreen reading modes: normal/margins/no margins (Viewer; Esc to exit)", Style::default().fg(text_primary_color))
            ]),
            Line::from(vec![
                Span::styled("    q / Ctrl-q      : ", Style::default().fg(text_secondary_color)),
                Span::styled("Quit application", Style::default().fg(text_primary_color))
            ]),
        ])
        .collect()
    }

    /// Install source, whether the source has moved on since this binary was
    /// built, and how to update. Shown under the version line.
    fn install_info_lines(&self, accent_color: Color, text_primary_color: Color, text_secondary_color: Color) -> Vec<Line<'static>> {
        let dim = Style::default().fg(text_secondary_color);
        let key = Style::default().fg(accent_color).add_modifier(Modifier::BOLD);
        let Some(status) = crate::install::cached_status() else {
            return vec![Line::from(Span::styled("    Checking install status…", dim))];
        };

        let mut lines = vec![Line::from(vec![
            Span::styled("    Installed from: ", dim),
            Span::styled(status.source_line(), Style::default().fg(text_primary_color)),
        ])];

        let status_style = if status.is_outdated() {
            Style::default().fg(self.palette.warning).add_modifier(Modifier::BOLD)
        } else {
            dim
        };
        let mark = if status.is_outdated() { "⚠ " } else if status.checked { "✓ " } else { "" };
        lines.push(Line::from(vec![
            Span::styled("    Status:         ", dim),
            Span::styled(format!("{mark}{}", status.pending_line()), status_style),
        ]));

        if let Some(cmd) = status.update_command() {
            lines.push(Line::from(vec![
                Span::styled("    Update:         ", dim),
                Span::styled(cmd, Style::default().fg(text_primary_color)),
            ]));
            lines.push(Line::from(vec![
                Span::styled("                    ", dim),
                Span::styled("U", key),
                Span::styled(" update & restart now  ·  ", dim),
                Span::styled("C", key),
                Span::styled(" copy command  ·  or run ", dim),
                Span::styled("mdc --self-update", key),
            ]));
        }
        lines
    }
}

/// Appends the file (and, for editors known to support it, a starting-line
/// flag) to `cmd`, so the editor opens showing roughly the same region the
/// internal viewer had scrolled to. Editors we don't recognize just get the
/// bare path — passing an unsupported flag could break the launch entirely.
fn apply_line_offset(cmd: &mut CommandBuilder, program: &str, path: &Path, line: Option<usize>) {
    let line = match line {
        Some(l) if l > 0 => l,
        _ => {
            cmd.arg(path);
            return;
        }
    };
    let basename = Path::new(program)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(program)
        .to_lowercase();
    match basename.as_str() {
        "vim" | "nvim" | "vi" | "gvim" | "view" | "nano" | "emacs" => {
            cmd.arg(format!("+{}", line));
            cmd.arg(path);
        }
        "micro" | "hx" | "helix" => {
            cmd.arg(format!("{}:{}", path.to_string_lossy(), line));
        }
        _ => {
            cmd.arg(path);
        }
    }
}

/// Encode a crossterm key event as the raw bytes a real terminal would send
/// for it, so it can be written straight into a PTY's input. Covers the
/// keys interactive editors (vim, nano, ...) actually rely on: control
/// chars (via Ctrl+letter), Alt as an Esc prefix, and standard xterm CSI/SS3
/// sequences for cursor/function keys.
fn pty_input_bytes(key: event::KeyEvent) -> Vec<u8> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    let mut bytes: Vec<u8> = match key.code {
        KeyCode::Char(c) if ctrl => match c.to_ascii_lowercase() {
            lower @ 'a'..='z' => vec![(lower as u8) - b'a' + 1],
            _ => match c {
                '[' => vec![0x1b],
                '\\' => vec![0x1c],
                ']' => vec![0x1d],
                '^' => vec![0x1e],
                '_' | '?' => vec![0x1f],
                '@' | ' ' => vec![0x00],
                _ => c.to_string().into_bytes(),
            },
        },
        KeyCode::Char(c) => c.to_string().into_bytes(),
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Tab => vec![0x09],
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Esc => vec![0x1b],
        KeyCode::Left => b"\x1b[D".to_vec(),
        KeyCode::Right => b"\x1b[C".to_vec(),
        KeyCode::Up => b"\x1b[A".to_vec(),
        KeyCode::Down => b"\x1b[B".to_vec(),
        KeyCode::Home => b"\x1b[H".to_vec(),
        KeyCode::End => b"\x1b[F".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::Insert => b"\x1b[2~".to_vec(),
        KeyCode::F(n) => f_key_bytes(n),
        _ => Vec::new(),
    };

    if alt && !bytes.is_empty() {
        bytes.insert(0, 0x1b);
    }

    bytes
}

fn f_key_bytes(n: u8) -> Vec<u8> {
    match n {
        1 => b"\x1bOP".to_vec(),
        2 => b"\x1bOQ".to_vec(),
        3 => b"\x1bOR".to_vec(),
        4 => b"\x1bOS".to_vec(),
        5 => b"\x1b[15~".to_vec(),
        6 => b"\x1b[17~".to_vec(),
        7 => b"\x1b[18~".to_vec(),
        8 => b"\x1b[19~".to_vec(),
        9 => b"\x1b[20~".to_vec(),
        10 => b"\x1b[21~".to_vec(),
        11 => b"\x1b[23~".to_vec(),
        12 => b"\x1b[24~".to_vec(),
        _ => Vec::new(),
    }
}

/// The visual row (after word-wrap, before scrolling) at which rendered
/// line `upto_line` begins — i.e. the total wrapped-row count of every line
/// before it. Delegates to `Paragraph::line_count`, which uses the exact
/// same word-wrapper the viewer renders with, so this stays in sync with it
/// automatically instead of re-implementing wrapping by hand.
fn wrapped_row_offset(text: &Text<'static>, upto_line: usize, width: u16) -> u16 {
    if upto_line == 0 || width == 0 {
        return 0;
    }
    let upto_line = upto_line.min(text.lines.len());
    let prefix = Text::from(text.lines[..upto_line].to_vec());
    Paragraph::new(prefix).wrap(Wrap { trim: false }).line_count(width) as u16
}

/// Reverses `wrapped_row_offset`: given a wrapped-row scroll position,
/// finds the rendered line whose visible top-of-viewport row that is.
fn rendered_line_for_scroll(text: &Text<'static>, scroll_offset: usize, width: u16) -> usize {
    let n = text.lines.len();
    if n == 0 {
        return 0;
    }
    let mut lo = 0usize;
    let mut hi = n;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let row = wrapped_row_offset(text, mid, width) as usize;
        if row <= scroll_offset {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo.saturating_sub(1).min(n - 1)
}

/// Case-insensitive substring search returning `(start, end)` byte ranges
/// into `line_text`. Walks `char_indices` rather than comparing against a
/// separately-lowercased copy of the string, so every returned offset is
/// guaranteed to fall on a char boundary of the original string even when
/// case-folding changes a character's UTF-8 byte length.
fn find_matches_in_line(line_text: &str, needle: &str) -> Vec<(usize, usize)> {
    let hay: Vec<(usize, char)> = line_text.char_indices().collect();
    let pat: Vec<char> = needle.chars().collect();
    let mut out = Vec::new();
    if pat.is_empty() || hay.len() < pat.len() {
        return out;
    }
    for start in 0..=hay.len() - pat.len() {
        let matched = pat
            .iter()
            .enumerate()
            .all(|(k, &pc)| chars_eq_ci(hay[start + k].1, pc));
        if matched {
            let byte_start = hay[start].0;
            let byte_end = hay
                .get(start + pat.len())
                .map(|&(idx, _)| idx)
                .unwrap_or(line_text.len());
            out.push((byte_start, byte_end));
        }
    }
    out
}

fn chars_eq_ci(a: char, b: char) -> bool {
    if a.is_ascii() && b.is_ascii() {
        a.to_ascii_lowercase() == b.to_ascii_lowercase()
    } else {
        a == b || a.to_lowercase().eq(b.to_lowercase())
    }
}

/// Overlays search-match highlighting onto a rendered line, splitting its
/// spans at the match boundaries while preserving each segment's original
/// foreground color/modifiers (only the background changes). `ranges` is
/// `(start, end, is_current_match)`, sorted ascending and non-overlapping.
fn highlight_line(
    line: &Line<'static>,
    ranges: &[(usize, usize, bool)],
    match_bg: Color,
    current_bg: Color,
    current_fg: Color,
) -> Line<'static> {
    let mut new_spans = Vec::new();
    let mut offset = 0usize;
    for span in &line.spans {
        let span_text: &str = span.content.as_ref();
        let span_start = offset;
        let span_end = offset + span_text.len();
        let mut cursor = span_start;
        for &(rs, re, is_current) in ranges {
            if re <= span_start || rs >= span_end {
                continue;
            }
            let seg_start = rs.max(span_start);
            let seg_end = re.min(span_end);
            if seg_start > cursor {
                new_spans.push(Span::styled(
                    span_text[cursor - span_start..seg_start - span_start].to_string(),
                    span.style,
                ));
            }
            let style = if is_current {
                span.style.bg(current_bg).fg(current_fg)
            } else {
                span.style.bg(match_bg)
            };
            new_spans.push(Span::styled(
                span_text[seg_start - span_start..seg_end - span_start].to_string(),
                style,
            ));
            cursor = seg_end.max(cursor);
        }
        if cursor < span_end {
            new_spans.push(Span::styled(span_text[cursor - span_start..].to_string(), span.style));
        }
        offset = span_end;
    }
    Line::from(new_spans)
}

pub fn is_media_file(path: &str) -> bool {
    let lower = path.to_lowercase();
    lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".gif")
        || lower.ends_with(".webp")
        || lower.ends_with(".svg")
        || lower.ends_with(".bmp")
        || lower.ends_with(".ico")
        || lower.ends_with(".mp4")
        || lower.ends_with(".webm")
        || lower.ends_with(".ogg")
        || lower.ends_with(".mov")
        || lower.ends_with(".mkv")
}

pub fn is_markdown_file(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".md") || lower.ends_with(".qmd")
}

pub fn is_video_file(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".mp4")
        || lower.ends_with(".webm")
        || lower.ends_with(".ogg")
        || lower.ends_with(".mov")
        || lower.ends_with(".mkv")
}

pub fn open_system_default(path: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(path).status()?;
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd").args(&["/C", "start", "", path]).status()?;
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::process::Command::new("xdg-open").arg(path).status()?;
    }
    Ok(())
}

/// Best-effort check for whether the MarkDown Commander desktop (GUI) app is
/// installed, so we can point the user at the download page if it isn't.
pub fn is_gui_installed() -> bool {
    #[cfg(target_os = "macos")]
    {
        let mut candidates = vec![PathBuf::from("/Applications/MarkDown Commander.app")];
        if let Some(home) = dirs::home_dir() {
            candidates.push(home.join("Applications/MarkDown Commander.app"));
        }
        candidates.iter().any(|p| p.exists())
    }
    #[cfg(target_os = "windows")]
    {
        let mut candidates: Vec<PathBuf> = Vec::new();
        for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Ok(base) = std::env::var(var) {
                candidates.push(
                    PathBuf::from(&base)
                        .join("MarkDown Commander")
                        .join("MarkDown Commander.exe"),
                );
            }
        }
        candidates.iter().any(|p| p.exists())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        // On Linux the GUI is launched via the `mdcmd` binary on PATH.
        if let Ok(path) = std::env::var("PATH") {
            std::env::split_paths(&path).any(|dir| dir.join("mdcmd").exists())
        } else {
            false
        }
    }
}

pub fn open_in_gui(path: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").args(&["-a", "MarkDown Commander", path]).status()?;
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd").args(&["/C", "start", "", "MarkDown Commander.exe", path]).status()?;
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::process::Command::new("mdcmd").arg(path).status()?;
    }
    Ok(())
}

/// Launch the MarkDown Commander GUI with no file (used by `mdc --gui`).
pub fn launch_gui() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").args(&["-a", "MarkDown Commander"]).status()?;
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd").args(&["/C", "start", "", "MarkDown Commander.exe"]).status()?;
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::process::Command::new("mdcmd").status()?;
    }
    Ok(())
}

pub fn list_directory(path: &Path) -> Result<Vec<FileEntry>> {
    if !path.exists() {
        return Err(anyhow::anyhow!("Directory does not exist: {}", path.display()));
    }
    if !path.is_dir() {
        return Err(anyhow::anyhow!("Path is not a directory: {}", path.display()));
    }

    let mut entries = Vec::new();
    let read_dir = fs::read_dir(path)?;

    for entry in read_dir {
        if let Ok(entry) = entry {
            let file_path = entry.path();
            let is_dir = file_path.is_dir();
            let name = entry.file_name().to_string_lossy().into_owned();

            // Skip hidden files/directories
            if name.starts_with('.') {
                continue;
            }

            entries.push(FileEntry {
                name,
                path: file_path.to_string_lossy().into_owned(),
                is_dir,
            });
        }
    }

    // Sort: directories first, then alphabetically by name (case-insensitive)
    entries.sort_by(|a, b| {
        if a.is_dir && !b.is_dir {
            std::cmp::Ordering::Less
        } else if !a.is_dir && b.is_dir {
            std::cmp::Ordering::Greater
        } else {
            a.name.to_lowercase().cmp(&b.name.to_lowercase())
        }
    });

    Ok(entries)
}




pub fn symbol_to_digit(c: char) -> Option<char> {
    match c {
        '!' => Some('1'),
        '@' => Some('2'),
        '#' => Some('3'),
        '$' => Some('4'),
        '%' => Some('5'),
        '^' => Some('6'),
        '&' => Some('7'),
        '*' => Some('8'),
        '(' => Some('9'),
        _ => None,
    }
}

#[cfg(test)]
mod sliced_image_tests {
    use super::*;
    use ratatui::buffer::Buffer;
    use ratatui::widgets::Widget;
    use ratatui::layout::Size;
    use ratatui_image::picker::Picker;

    /// A `SlicedProtocol::Sliced` (the per-row variant iTerm2 uses) with one
    /// solid-color row per slice, so each rendered row is identifiable.
    fn sliced_rows(rows: u16, width: u16) -> SlicedProtocol {
        let picker = Picker::halfblocks();
        let font = picker.font_size();
        let slices = (0..rows)
            .map(|i| {
                let img = image::RgbImage::from_pixel(
                    (width * font.width) as u32,
                    font.height as u32,
                    image::Rgb([10 * i as u8 + 20, 0, 0]),
                );
                picker
                    .new_protocol(img.into(), Size::new(width, 1), Resize::Fit(None))
                    .unwrap()
            })
            .collect();
        SlicedProtocol::Sliced(slices)
    }

    /// An image taller than the viewport, scrolled so it's cut off at both the
    /// top and the bottom, must not draw past the bottom of the viewport.
    /// ratatui-image 11.0.6/12.0.0 drew `min(skip, drop)` extra rows there
    /// (fixed upstream in 13.0.0-rc.3).
    #[test]
    fn mid_scroll_image_stays_inside_viewport() {
        let protocol = sliced_rows(10, 4);
        let viewport = Rect::new(0, 2, 4, 4);
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 12));

        // Scrolled down 3 rows: rows 3..7 of the 10 are visible.
        SlicedImage::new(&protocol, SignedPosition::from((0, -3))).render(viewport, &mut buf);

        let blank = Buffer::empty(Rect::new(0, 0, 4, 1));
        for y in (0..viewport.top()).chain(viewport.bottom()..buf.area.height) {
            for x in 0..buf.area.width {
                assert_eq!(buf[(x, y)], blank[(0, 0)], "image drawn outside viewport at row {y}");
            }
        }
        for y in viewport.top()..viewport.bottom() {
            let expected = 10 * (y - viewport.top() + 3) as u8 + 20;
            let bg = buf[(0, y)].bg;
            let fg = buf[(0, y)].fg;
            let red = |c: ratatui::style::Color| match c {
                ratatui::style::Color::Rgb(r, _, _) => Some(r),
                _ => None,
            };
            assert!(
                red(bg) == Some(expected) || red(fg) == Some(expected),
                "row {y}: expected image row with red={expected}, got fg={fg:?} bg={bg:?}"
            );
        }
    }
}
