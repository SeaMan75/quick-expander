//! Core domain models, configuration structures, and IPC event definitions.
//!
//! This crate has zero external runtime dependencies (aside from `serde`) and defines
//! the shared vocabulary used across `storage`, `engine`, `win-hook`, and `app-gui`.

use serde::{Deserialize, Serialize};

/// Unique identifier for a folder in the SQLite database.
pub type FolderId = i64;

/// Unique identifier for a snippet in the SQLite database.
pub type SnippetId = i64;

/// Unique identifier for a clipboard history entry in the SQLite database.
pub type ClipboardEntryId = i64;

/// Represents a hierarchical folder used to organize snippets in the GUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    /// Primary key in the `folders` table.
    pub id: FolderId,
    /// Optional parent folder ID for nested trees (`None` means root level).
    pub parent_id: Option<FolderId>,
    /// Display name of the folder.
    pub name: String,
    /// Manual ordering weight within the same hierarchy level.
    pub sort_order: i32,
}

/// Defines how the snippet's `content` string should be interpreted and executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SnippetKind {
    /// Plain static text pasted directly without placeholder parsing.
    #[default]
    PlainText,
    /// Template containing dynamic tags such as `{{date:...}}`, `{{form:...}}`, or `{{clipboard:...}}`.
    RichTemplate,
    /// Sequence of simulated keyboard shortcuts and navigation keys (e.g., `{Tab}`, `{Enter}`).
    Keystrokes,
}

impl SnippetKind {
    /// Converts the enum variant to its canonical SQLite string representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PlainText => "plain_text",
            Self::RichTemplate => "rich_template",
            Self::Keystrokes => "keystrokes",
        }
    }

    /// Parses a SQLite string value back into [`SnippetKind`], falling back to [`SnippetKind::PlainText`].
    pub fn from_db_str(value: &str) -> Self {
        match value {
            "rich_template" => Self::RichTemplate,
            "keystrokes" => Self::Keystrokes,
            _ => Self::PlainText,
        }
    }
}

/// Extensible execution flags serialized as JSON inside the `snippets.options_json` column.
///
/// # Extension Point
/// Add new per-snippet behavioral flags here (e.g., `delay_ms`, `auto_enter`, `regex_trigger`).
/// Using `#[serde(default)]` ensures backward compatibility with existing database rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SnippetOptions {
    /// Whether the abbreviation trigger requires an exact case match.
    pub case_sensitive: bool,
    /// Whether the trigger must be preceded by whitespace or punctuation (prevents mid-word expansion).
    pub word_boundary: bool,
    /// Optional whitelist of target executable names (e.g., `["WINWORD.EXE", "code.exe"]`).
    /// If empty, the snippet is active in all applications.
    pub allowed_apps: Vec<String>,
    /// Optional blacklist of target executable names where expansion is suppressed.
    pub excluded_apps: Vec<String>,
    /// Whether to preserve the current system clipboard contents after pasting a large snippet.
    pub restore_clipboard: bool,
}

impl Default for SnippetOptions {
    fn default() -> Self {
        Self {
            case_sensitive: false,
            word_boundary: true,
            allowed_apps: Vec::new(),
            excluded_apps: Vec::new(),
            restore_clipboard: true,
        }
    }
}

/// Core entity representing a text expansion rule, template, or macro.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snippet {
    /// Primary key in the `snippets` table (`0` indicates an unsaved draft).
    pub id: SnippetId,
    /// Optional parent folder ID.
    pub folder_id: Option<FolderId>,
    /// Human-readable title shown in search overlays and the main editor.
    pub title: String,
    /// Optional typed abbreviation that triggers expansion (e.g., `;addr`).
    /// `None` means the snippet can only be triggered via the quick-search GUI popup.
    pub trigger: Option<String>,
    /// Raw body of the snippet (static text, template with placeholders, or keystroke sequence).
    pub content: String,
    /// Execution mode for `content`.
    pub kind: SnippetKind,
    /// Behavioral flags stored as JSON in SQLite.
    pub options: SnippetOptions,
    /// Whether this snippet is currently active in the background engine.
    pub is_enabled: bool,
    /// Unix timestamp (seconds) of the last modification.
    pub updated_at: i64,
}

/// Data transfer object used when inserting or updating a [`Snippet`] in storage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsertSnippet {
    /// Existing ID when updating, or `None` when creating a new record.
    pub id: Option<SnippetId>,
    pub folder_id: Option<FolderId>,
    pub title: String,
    pub trigger: Option<String>,
    pub content: String,
    pub kind: SnippetKind,
    pub options: SnippetOptions,
    pub is_enabled: bool,
}

/// Discriminates the payload type stored in the clipboard history table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardContentType {
    /// Standard UTF-8 plain text.
    #[default]
    Text,
    /// File system paths copied in Explorer (`CF_HDROP`).
    Files,
    /// Image data or cached path reference.
    Image,
}

impl ClipboardContentType {
    /// Converts the variant to its canonical SQLite string representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Files => "files",
            Self::Image => "image",
        }
    }

    /// Parses a SQLite string value back into [`ClipboardContentType`].
    pub fn from_db_str(value: &str) -> Self {
        match value {
            "files" => Self::Files,
            "image" => Self::Image,
            _ => Self::Text,
        }
    }
}

/// Represents a captured item from the system clipboard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardEntry {
    /// Primary key in the `clipboard_history` table.
    pub id: ClipboardEntryId,
    /// Type of captured clipboard payload.
    pub content_type: ClipboardContentType,
    /// Searchable UTF-8 text representation (or newline-separated paths for `Files`).
    pub text_content: Option<String>,
    /// Optional raw binary payload for non-text formats.
    pub blob_data: Option<Vec<u8>>,
    /// Name of the process from which the content was copied (if available).
    pub source_app: Option<String>,
    /// Pinned items survive automatic history pruning.
    pub is_pinned: bool,
    /// Unix timestamp (seconds) when the clip was captured.
    pub created_at: i64,
}

/// Describes an interactive input field parsed from a `{{form:...}}` placeholder.
///
/// # Extension Point
/// Extend [`FormFieldKind`] to support date pickers, checkboxes, or multi-line text areas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FormFieldKind {
    /// Single-line text input box.
    Text { default_value: Option<String> },
    /// Dropdown or radio selection list.
    Select { options: Vec<String> },
}

/// A single form field definition rendered in the popup prompt before text expansion completes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormField {
    /// Variable identifier referenced inside the template.
    pub name: String,
    /// User-facing label displayed next to the input widget.
    pub label: String,
    /// Input control type and configuration.
    pub kind: FormFieldKind,
}

/// Events emitted by the background `win-hook` / `engine` threads toward `app-gui`.
///
/// # Extension Point
/// Add new variants here when adding global hotkeys (e.g., snippet search palette).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineEvent {
    /// A snippet containing `{{form:...}}` placeholders matched and requires user input.
    OpenFormPrompt {
        snippet_id: SnippetId,
        title: String,
        fields: Vec<FormField>,
        /// Handle (`HWND` as `isize`) of the target window to refocus before pasting.
        target_hwnd: isize,
    },
    /// Multiple active snippets share the same typed trigger; ask the user to pick one.
    OpenSnippetPicker {
        trigger: String,
        candidates: Vec<Snippet>,
        target_hwnd: isize,
    },
    /// User pressed the global hotkey to open the quick snippet search palette.
    OpenSnippetSearch { target_hwnd: isize },
    /// User pressed the global hotkey to open the multi-clip paste overlay.
    OpenClipboardOverlay { target_hwnd: isize },

    /// A new item was captured by the OS clipboard listener and persisted.
    ClipboardUpdated(ClipboardEntryId),
}

/// Commands sent from `app-gui` back to the background `engine` / `win-hook` workers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineCommand {
    /// Reloads all active triggers into the in-memory lookup index after DB edits.
    ReloadSnippets,
    /// Executes a specific snippet chosen from the disambiguation picker dialog.
    ExecuteSnippet {
        snippet_id: SnippetId,
        target_hwnd: isize,
    },

    /// Submits completed form values so the engine can render and paste the final text.
    SubmitForm {
        snippet_id: SnippetId,
        values: Vec<(String, String)>,
        target_hwnd: isize,
    },
    /// Pastes one or more selected clipboard entries concatenated with a separator.
    PasteClipboardEntries {
        entry_ids: Vec<ClipboardEntryId>,
        separator: String,
        target_hwnd: isize,
    },
    /// Temporarily pauses or resumes keyboard hook expansion.
    SetPaused(bool),
}
