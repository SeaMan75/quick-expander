//! Core template parsing, dynamic placeholder evaluation, and fast abbreviation matching.
//!
//! This crate is completely platform-agnostic and side-effect free: it converts typed character
//! streams into match events and compiles templates into concrete execution steps (`ActionStep`)
//! that `win-hook` can replay via OS input APIs.

use std::collections::{HashMap, VecDeque};

use chrono::Local;
use domain::{FormField, FormFieldKind, Snippet, SnippetKind, SnippetOptions};
use thiserror::Error;

/// Maximum number of recent characters retained in the rolling typing buffer.
const DEFAULT_HISTORY_CAPACITY: usize = 64;

/// Errors that can occur during template parsing or placeholder evaluation.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum EngineError {
    /// A placeholder tag `{{...}}` was opened without a matching closing `}}`.
    #[error("Unclosed placeholder tag starting at byte offset {0}")]
    UnclosedTag(usize),

    /// Unknown or malformed placeholder directive inside `{{...}}`.
    #[error("Invalid placeholder syntax: '{0}'")]
    InvalidPlaceholder(String),

    /// Referenced clipboard offset could not be resolved by the provided lookup callback.
    #[error("Clipboard history entry at offset {0} is unavailable")]
    MissingClipboardEntry(usize),
}

/// High-level virtual keys supported inside `{{key:...}}` placeholders and `Keystrokes` snippets.
///
/// # Extension Point
/// Add new key variants here (e.g., `F1..F12`, `Home`, `End`, `PageUp`, `CtrlC`) and map them
/// in `win-hook` when translating [`ActionStep::KeyPress`] into Win32 `VIRTUAL_KEY` codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VirtualKeySpec {
    Enter,
    Tab,
    Escape,
    Backspace,
    Delete,
    Up,
    Down,
    Left,
    Right,
    /// Arbitrary key combination chord such as `Ctrl+B`, `Alt+Tab`, or `Ctrl+Shift+V`.
    Combo(String),
}

impl VirtualKeySpec {
    /// Parses a key name from inside `{{key:...}}` (case-insensitive for standard keys).
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "enter" | "return" => Self::Enter,
            "tab" => Self::Tab,
            "esc" | "escape" => Self::Escape,
            "backspace" | "bs" => Self::Backspace,
            "del" | "delete" => Self::Delete,
            "up" => Self::Up,
            "down" => Self::Down,
            "left" => Self::Left,
            "right" => Self::Right,
            _ => Self::Combo(trimmed.to_string()),
        }
    }
}

/// Atomic output instruction produced after evaluating a snippet template.
///
/// `win-hook` executes a `Vec<ActionStep>` sequentially after erasing the typed trigger characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionStep {
    /// Insert a literal UTF-8 text block (either via clipboard paste or Unicode `SendInput`).
    InsertText(String),
    /// Simulate pressing and releasing a special key or shortcut chord.
    KeyPress(VirtualKeySpec),
    /// Pause execution for the specified number of milliseconds (useful between UI keystrokes).
    DelayMs(u64),
}

/// Result of attempting to render a [`Snippet`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderOutcome {
    /// Snippet requires interactive user input via a GUI popup form before steps can be generated.
    RequiresForm { fields: Vec<FormField> },
    /// Snippet is fully resolved into executable output steps.
    Ready {
        steps: Vec<ActionStep>,
        restore_clipboard: bool,
    },
}

/// Internal parsed representation of a single segment inside a template string.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TemplateNode {
    Literal(String),
    Date { format: String },
    Clipboard { offset: usize },
    Key { spec: VirtualKeySpec },
    Delay { millis: u64 },
    Form(FormField),
    Cursor,
}

/// Parses a raw template string into an AST of [`TemplateNode`] items.
///
/// Supported syntax:
/// - `{{date:%Y-%m-%d}}` or `{{date}}` (defaults to `%d.%m.%Y`)
/// - `{{time:%H:%M}}` or `{{time}}` (defaults to `%H:%M`)
/// - `{{clipboard:0}}` or `{{clipboard}}` (0 = most recent clip, 1 = previous clip, etc.)
/// - `{{key:Tab}}`, `{{key:Enter}}`, `{{key:Ctrl+V}}`
/// - `{{delay:150}}` (pause in milliseconds)
/// - `{{form:var_name|Label|text}}` or `{{form:var_name|Label|select:Opt1,Opt2}}`
///   (short form `{{form:Label|text}}` uses `Label` as both variable name and display label)
///
/// # Extension Point
/// Add new `{{directive:arg}}` branches inside `parse_tag` to support shell commands,
/// random numbers, or cursor positioning markers.
fn parse_template(input: &str) -> Result<Vec<TemplateNode>, EngineError> {
    let mut nodes = Vec::new();
    let mut cursor = 0;

    while cursor < input.len() {
        let rest = &input[cursor..];
        if let Some(rel_start) = rest.find("{{") {
            let tag_start = cursor + rel_start;
            if rel_start > 0 {
                nodes.push(TemplateNode::Literal(rest[..rel_start].to_string()));
            }

            let after_open = &input[tag_start + 2..];
            let Some(rel_end) = after_open.find("}}") else {
                return Err(EngineError::UnclosedTag(tag_start));
            };

            let tag_body = after_open[..rel_end].trim();
            nodes.push(parse_tag(tag_body)?);
            cursor = tag_start + 2 + rel_end + 2;
        } else {
            nodes.push(TemplateNode::Literal(rest.to_string()));
            break;
        }
    }

    Ok(nodes)
}

/// Parses the inner expression of a single `{{...}}` tag.
fn parse_tag(tag_body: &str) -> Result<TemplateNode, EngineError> {
    if tag_body.is_empty() {
        return Err(EngineError::InvalidPlaceholder(tag_body.to_string()));
    }

    let (directive, arg) = match tag_body.split_once(':') {
        Some((d, a)) => (d.trim().to_ascii_lowercase(), Some(a.trim())),
        None => (tag_body.to_ascii_lowercase(), None),
    };

    match directive.as_str() {
        "date" => {
            let fmt = arg.filter(|s| !s.is_empty()).unwrap_or("%d.%m.%Y");
            Ok(TemplateNode::Date {
                format: fmt.to_string(),
            })
        }
        "time" => {
            let fmt = arg.filter(|s| !s.is_empty()).unwrap_or("%H:%M");
            Ok(TemplateNode::Date {
                format: fmt.to_string(),
            })
        }
        "clipboard" | "clip" => {
            let offset = match arg {
                None | Some("") => 0,
                Some(num_str) => num_str
                    .parse::<usize>()
                    .map_err(|_| EngineError::InvalidPlaceholder(tag_body.to_string()))?,
            };
            Ok(TemplateNode::Clipboard { offset })
        }
        "key" => {
            let key_raw = arg
                .filter(|s| !s.is_empty())
                .ok_or_else(|| EngineError::InvalidPlaceholder(tag_body.to_string()))?;
            Ok(TemplateNode::Key {
                spec: VirtualKeySpec::parse(key_raw),
            })
        }
        "delay" => {
            let ms_raw = arg
                .filter(|s| !s.is_empty())
                .ok_or_else(|| EngineError::InvalidPlaceholder(tag_body.to_string()))?;
            let millis = ms_raw
                .parse::<u64>()
                .map_err(|_| EngineError::InvalidPlaceholder(tag_body.to_string()))?;
            Ok(TemplateNode::Delay { millis })
        }
        "form" => {
            let spec_raw = arg
                .filter(|s| !s.is_empty())
                .ok_or_else(|| EngineError::InvalidPlaceholder(tag_body.to_string()))?;
            Ok(TemplateNode::Form(parse_form_field(spec_raw)?))
        }
        "cursor" | "curor" => Ok(TemplateNode::Cursor),
        _ => Err(EngineError::InvalidPlaceholder(tag_body.to_string())),
    }
}

/// Parses a form definition after `{{form:`.
///
/// Supported formats:
/// - `Name|text` or `Name|text:DefaultValue`
/// - `var_id|Display Label|text:DefaultValue`
/// - `Role|select:Admin,User,Guest`
/// - `role_id|User Role|select:Admin,User,Guest`
fn parse_form_field(spec: &str) -> Result<FormField, EngineError> {
    let parts: Vec<&str> = spec.split('|').map(str::trim).collect();

    let (name, label, type_part) = match parts.as_slice() {
        [single] if !single.is_empty() => (*single, *single, "text"),
        [name_and_label, kind_spec] if !name_and_label.is_empty() => {
            (*name_and_label, *name_and_label, *kind_spec)
        }
        [var_name, display_label, kind_spec]
            if !var_name.is_empty() && !display_label.is_empty() =>
        {
            (*var_name, *display_label, *kind_spec)
        }
        _ => return Err(EngineError::InvalidPlaceholder(format!("form:{spec}"))),
    };

    let (kind_name, kind_arg) = match type_part.split_once(':') {
        Some((k, a)) => (k.trim().to_ascii_lowercase(), Some(a.trim())),
        None => (type_part.to_ascii_lowercase(), None),
    };

    let kind = match kind_name.as_str() {
        "text" | "" => FormFieldKind::Text {
            default_value: kind_arg.filter(|s| !s.is_empty()).map(str::to_string),
        },
        "select" => {
            let opts_raw = kind_arg
                .filter(|s| !s.is_empty())
                .ok_or_else(|| EngineError::InvalidPlaceholder(format!("form:{spec}")))?;
            let options: Vec<String> = opts_raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            if options.is_empty() {
                return Err(EngineError::InvalidPlaceholder(format!("form:{spec}")));
            }
            FormFieldKind::Select { options }
        }
        _ => return Err(EngineError::InvalidPlaceholder(format!("form:{spec}"))),
    };

    Ok(FormField {
        name: name.to_string(),
        label: label.to_string(),
        kind,
    })
}

/// Evaluates a [`Snippet`] into either a form prompt request or concrete [`ActionStep`]s.
///
/// # Parameters
/// - `snippet`: The matched snippet definition.
/// - `form_values`: Optional map of submitted form field values (`None` on initial trigger).
/// - `clipboard_lookup`: Closure resolving a 0-based clipboard history offset to text.
pub fn evaluate_snippet<F>(
    snippet: &Snippet,
    form_values: Option<&HashMap<String, String>>,
    mut clipboard_lookup: F,
) -> Result<RenderOutcome, EngineError>
where
    F: FnMut(usize) -> Option<String>,
{
    match snippet.kind {
        SnippetKind::PlainText => Ok(RenderOutcome::Ready {
            steps: vec![ActionStep::InsertText(snippet.content.clone())],
            restore_clipboard: snippet.options.restore_clipboard,
        }),
        SnippetKind::Keystrokes => {
            let steps = parse_keystroke_sequence(&snippet.content);
            Ok(RenderOutcome::Ready {
                steps,
                restore_clipboard: snippet.options.restore_clipboard,
            })
        }
        SnippetKind::RichTemplate => {
            let nodes = parse_template(&snippet.content)?;

            // Collect all unique form fields first if form values have not yet been supplied.
            if form_values.is_none() {
                let mut fields = Vec::new();
                for node in &nodes {
                    if let TemplateNode::Form(field) = node {
                        if !fields
                            .iter()
                            .any(|existing: &FormField| existing.name == field.name)
                        {
                            fields.push(field.clone());
                        }
                    }
                }
                if !fields.is_empty() {
                    return Ok(RenderOutcome::RequiresForm { fields });
                }
            }

            let empty_map = HashMap::new();
            let values = form_values.unwrap_or(&empty_map);
            let mut steps: Vec<ActionStep> = Vec::new();
            let mut cursor_seen = false;
            let mut chars_after_cursor: usize = 0;

            for node in nodes {
                match node {
                    TemplateNode::Literal(text) => {
                        if cursor_seen {
                            chars_after_cursor += text.chars().count();
                        }
                        push_text_step(&mut steps, text);
                    }
                    TemplateNode::Date { format } => {
                        let formatted = Local::now().format(&format).to_string();
                        if cursor_seen {
                            chars_after_cursor += formatted.chars().count();
                        }
                        push_text_step(&mut steps, formatted);
                    }
                    TemplateNode::Clipboard { offset } => {
                        let clip_text = clipboard_lookup(offset)
                            .ok_or(EngineError::MissingClipboardEntry(offset))?;
                        if cursor_seen {
                            chars_after_cursor += clip_text.chars().count();
                        }
                        push_text_step(&mut steps, clip_text);
                    }
                    TemplateNode::Form(field) => {
                        let val = values
                            .get(&field.name)
                            .cloned()
                            .unwrap_or_else(|| default_field_value(&field));
                        if cursor_seen {
                            chars_after_cursor += val.chars().count();
                        }
                        push_text_step(&mut steps, val);
                    }
                    TemplateNode::Key { spec } => {
                        steps.push(ActionStep::KeyPress(spec));
                    }
                    TemplateNode::Delay { millis } => {
                        steps.push(ActionStep::DelayMs(millis));
                    }
                    TemplateNode::Cursor => {
                        cursor_seen = true;
                        chars_after_cursor = 0;
                    }
                }
            }

            for _ in 0..chars_after_cursor {
                steps.push(ActionStep::KeyPress(VirtualKeySpec::Left));
            }

            Ok(RenderOutcome::Ready {
                steps,
                restore_clipboard: snippet.options.restore_clipboard,
            })
        }
    }
}

/// Coalesces adjacent [`ActionStep::InsertText`] steps into a single string operation
/// so `win-hook` performs fewer clipboard/input roundtrips.
fn push_text_step(steps: &mut Vec<ActionStep>, text: String) {
    if text.is_empty() {
        return;
    }
    if let Some(ActionStep::InsertText(existing)) = steps.last_mut() {
        existing.push_str(&text);
    } else {
        steps.push(ActionStep::InsertText(text));
    }
}

/// Extracts a fallback value if a form field was omitted from `form_values`.
fn default_field_value(field: &FormField) -> String {
    match &field.kind {
        FormFieldKind::Text { default_value } => default_value.clone().unwrap_or_default(),
        FormFieldKind::Select { options } => options.first().cloned().unwrap_or_default(),
    }
}

/// Parses a `SnippetKind::Keystrokes` string such as `"admin{Tab}secret{Enter}"` into steps.
fn parse_keystroke_sequence(input: &str) -> Vec<ActionStep> {
    let mut steps = Vec::new();
    let mut cursor = 0;

    while cursor < input.len() {
        let rest = &input[cursor..];
        if let Some(open_idx) = rest.find('{') {
            if open_idx > 0 {
                push_text_step(&mut steps, rest[..open_idx].to_string());
            }
            let after_open = &rest[open_idx + 1..];
            if let Some(close_idx) = after_open.find('}') {
                let key_name = &after_open[..close_idx];
                if !key_name.is_empty() {
                    steps.push(ActionStep::KeyPress(VirtualKeySpec::parse(key_name)));
                }
                cursor += open_idx + 1 + close_idx + 1;
            } else {
                // Treat stray `{` without closing `}` as literal text.
                push_text_step(&mut steps, rest[open_idx..].to_string());
                break;
            }
        } else {
            push_text_step(&mut steps, rest.to_string());
            break;
        }
    }

    steps
}

// =============================================================================
// FAST IN-MEMORY ABBREVIATION MATCHER
// =============================================================================

/// Lightweight trigger entry stored inside [`TriggerMatcher`].
#[derive(Debug, Clone)]
struct CompiledTrigger {
    snippet: Snippet,
    /// Original trigger characters (used for exact case-sensitive checks and backspace count).
    trigger_chars: Vec<char>,
    /// Lowercased trigger characters (used for fast case-insensitive suffix checks).
    lower_chars: Vec<char>,
}

/// Result returned when the rolling typing buffer matches an active snippet trigger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerMatch {
    /// Matched snippet definition.
    pub snippet: Snippet,
    /// Exact alias variant that matched (useful when `trigger` has `|` alternatives).
    pub matched_trigger: String,
    /// Number of typed characters (`Backspace` presses) that must be erased before pasting.
    pub chars_to_erase: usize,
}

/// Rolling character buffer and suffix matcher for real-time abbreviation detection.
///
/// # Performance Note
/// Designed for zero allocations per keystroke: keeps a fixed-capacity `VecDeque<char>` and
/// scans triggers sorted longest-first so longer triggers take priority over shorter suffixes.
pub struct TriggerMatcher {
    history: VecDeque<char>,
    capacity: usize,
    triggers: Vec<CompiledTrigger>,
}

impl Default for TriggerMatcher {
    fn default() -> Self {
        Self::new(DEFAULT_HISTORY_CAPACITY)
    }
}

impl TriggerMatcher {
    /// Creates an empty matcher with the specified rolling character buffer capacity.
    pub fn new(capacity: usize) -> Self {
        Self {
            history: VecDeque::with_capacity(capacity),
            capacity: capacity.max(16),
            triggers: Vec::new(),
        }
    }

    /// Replaces the active trigger set from a fresh database query.
    /// Automatically filters out disabled snippets or entries with empty triggers.
    pub fn reload(&mut self, snippets: Vec<Snippet>) {
        let mut compiled: Vec<CompiledTrigger> = snippets
            .into_iter()
            .filter(|s| s.is_enabled)
            .flat_map(|s| {
                let parts: Vec<String> = s
                    .trigger
                    .as_deref()
                    .unwrap_or("")
                    .split('|')
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_string)
                    .collect();

                parts.into_iter().map(move |trig| {
                    let trigger_chars: Vec<char> = trig.chars().collect();
                    let lower_chars: Vec<char> =
                        trig.chars().flat_map(char::to_lowercase).collect();
                    CompiledTrigger {
                        snippet: s.clone(),
                        trigger_chars,
                        lower_chars,
                    }
                })
            })
            .collect();

        // Sort longest triggers first so e.g. `;addr2` wins over `;addr` if overlapping.
        compiled.sort_by(|a, b| b.trigger_chars.len().cmp(&a.trigger_chars.len()));
        self.triggers = compiled;
    }

    /// Appends a newly typed character and checks whether the buffer suffix matches any trigger.
    ///
    /// # Parameters
    /// - `ch`: Unicode character produced by the keyboard hook.
    /// - `active_app`: Lowercased executable name of the foreground window (e.g., `"notepad.exe"`),
    ///   used to enforce `allowed_apps` and `excluded_apps`.
    pub fn push_char(&mut self, ch: char, active_app: Option<&str>) -> Vec<TriggerMatch> {
        if self.history.len() == self.capacity {
            self.history.pop_front();
        }
        self.history.push_back(ch);

        let hist_len = self.history.len();
        let mut matches: Vec<TriggerMatch> = Vec::new();
        let mut best_len: Option<usize> = None;

        for entry in &self.triggers {
            let trig_len = entry.trigger_chars.len();
            if let Some(max_len) = best_len {
                if trig_len < max_len {
                    break;
                }
            }
            if trig_len > hist_len {
                continue;
            }

            if !is_app_allowed(&entry.snippet.options, active_app) {
                continue;
            }

            let start_idx = hist_len - trig_len;

            // Enforce word boundary: character immediately preceding the trigger must not be alphanumeric.
            if entry.snippet.options.word_boundary && start_idx > 0 {
                let prev_char = self.history[start_idx - 1];
                if prev_char.is_alphanumeric() || prev_char == '_' {
                    continue;
                }
            }

            let matched = if entry.snippet.options.case_sensitive {
                entry
                    .trigger_chars
                    .iter()
                    .enumerate()
                    .all(|(i, &tc)| self.history[start_idx + i] == tc)
            } else {
                // Compare lowercased characters against lowercased trigger.
                let mut hist_lower = self
                    .history
                    .iter()
                    .skip(start_idx)
                    .flat_map(|c| c.to_lowercase());
                entry
                    .lower_chars
                    .iter()
                    .all(|&lc| hist_lower.next() == Some(lc))
                    && hist_lower.next().is_none()
            };

            if matched {
                best_len = Some(trig_len);
                if !matches.iter().any(|m| m.snippet.id == entry.snippet.id) {
                    matches.push(TriggerMatch {
                        snippet: entry.snippet.clone(),
                        matched_trigger: entry.trigger_chars.iter().collect(),
                        chars_to_erase: trig_len,
                    });
                }
            }
        }

        if !matches.is_empty() {
            self.history.clear();
        }

        matches
    }

    /// Removes the last character from the rolling buffer when the user presses `Backspace`.
    pub fn handle_backspace(&mut self) {
        self.history.pop_back();
    }

    /// Clears the rolling character buffer (call on mouse clicks, arrow keys, or window focus change).
    pub fn clear_history(&mut self) {
        self.history.clear();
    }
}

/// Checks whether `active_app` passes `allowed_apps` and `excluded_apps` filters.
fn is_app_allowed(options: &SnippetOptions, active_app: Option<&str>) -> bool {
    let Some(app) = active_app else {
        // If active process could not be determined, allow only snippets without a strict whitelist.
        return options.allowed_apps.is_empty();
    };

    if options
        .excluded_apps
        .iter()
        .any(|ex| ex.eq_ignore_ascii_case(app))
    {
        return false;
    }

    if !options.allowed_apps.is_empty()
        && !options
            .allowed_apps
            .iter()
            .any(|al| al.eq_ignore_ascii_case(app))
    {
        return false;
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snippet(trigger: &str, content: &str, kind: SnippetKind) -> Snippet {
        Snippet {
            id: 1,
            folder_id: None,
            title: "Test".into(),
            trigger: Some(trigger.into()),
            content: content.into(),
            kind,
            options: SnippetOptions::default(),
            is_enabled: true,
            updated_at: 0,
        }
    }

    #[test]
    fn trigger_matching_with_word_boundary_and_backspace() {
        let mut matcher = TriggerMatcher::default();
        matcher.reload(vec![sample_snippet(
            ";hi",
            "Hello!",
            SnippetKind::PlainText,
        )]);

        // Mid-word should not match because word_boundary defaults to true.
        for ch in "abc;hi".chars() {
            assert!(matcher.push_char(ch, Some("notepad.exe")).is_empty());
        }

        matcher.clear_history();

        // Typing with a typo + Backspace should recover and match.
        assert!(matcher.push_char(';', Some("notepad.exe")).is_empty());
        assert!(matcher.push_char('x', Some("notepad.exe")).is_empty());
        matcher.handle_backspace();
        assert!(matcher.push_char('h', Some("notepad.exe")).is_empty());
        let found = matcher.push_char('i', Some("notepad.exe"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].chars_to_erase, 3);
    }

    #[test]
    fn template_with_form_and_clipboard() {
        let snip = sample_snippet(
            ";rep",
            "Dear {{form:Client|text:Partner}}, quote: {{clipboard:1}}!",
            SnippetKind::RichTemplate,
        );

        // First pass detects required form fields.
        let initial = evaluate_snippet(&snip, None, |_| Some("clip".into())).unwrap();
        match initial {
            RenderOutcome::RequiresForm { fields } => {
                assert_eq!(fields.len(), 1);
                assert_eq!(fields[0].name, "Client");
            }
            _ => panic!("Expected RequiresForm"),
        }

        // Second pass with submitted form values resolves final steps.
        let mut values = HashMap::new();
        values.insert("Client".into(), "Alex".into());

        let ready = evaluate_snippet(&snip, Some(&values), |offset| {
            if offset == 1 {
                Some("42".into())
            } else {
                None
            }
        })
        .unwrap();

        assert_eq!(
            ready,
            RenderOutcome::Ready {
                steps: vec![ActionStep::InsertText("Dear Alex, quote: 42!".into())],
                restore_clipboard: true,
            }
        );
    }

    #[test]
    fn keystrokes_snippet_parsing() {
        let snip = sample_snippet(";login", "user{Tab}pass{Enter}", SnippetKind::Keystrokes);
        let outcome = evaluate_snippet(&snip, None, |_| None).unwrap();

        assert_eq!(
            outcome,
            RenderOutcome::Ready {
                steps: vec![
                    ActionStep::InsertText("user".into()),
                    ActionStep::KeyPress(VirtualKeySpec::Tab),
                    ActionStep::InsertText("pass".into()),
                    ActionStep::KeyPress(VirtualKeySpec::Enter),
                ],
                restore_clipboard: true,
            }
        );
    }
}
