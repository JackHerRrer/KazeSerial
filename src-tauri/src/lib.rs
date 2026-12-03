mod log_file;
mod log_store;
mod mcp;
mod serial_splitter;
mod tail_splitter;

use log_file::{LogFileSettings, LogFiles};
use log_store::{LogRecord, LogSource, LogStore};
use regex::Regex;
use rayon::prelude::*;
use serial_splitter::SerialSplitter;
use serialport::{SerialPort, SerialPortType};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tail_splitter::{decode_utf8, TailSplitter};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tokio::sync::{Mutex, Notify};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum HighlightSelectMode {
    #[default]
    Match,
    WholeLine,
    Custom,
}

#[derive(Clone, serde::Deserialize)]
struct AdvancedSelectionMessage {
    color: String,
    custom_select: String,
}

#[derive(Clone)]
struct AdvancedSelectionSetting {
    color: String,
    custom_groups: Vec<usize>,
}

#[derive(Clone)]
struct ColoredSpan<'a> {
    start: usize,
    end: usize,
    color: &'a str,
}

#[derive(Clone, serde::Deserialize)]
struct HighlightMessage {
    text: String,
    color: String,
    is_regex: bool,
    #[serde(default = "default_true")]
    case_sensitive: bool,
    #[serde(default)]
    select_mode: HighlightSelectMode,
    /// Per-group colors of the `custom` mode (Advanced in the Highlight tab)
    #[serde(default)]
    advanced_selections: Vec<AdvancedSelectionMessage>,
    focus: bool,
    remove: bool,
}

#[derive(Clone)]
struct HighlightSettings {
    color: String,
    /// `Custom` only for a regex with at least one advanced selection
    select_mode: HighlightSelectMode,
    advanced_custom: Vec<AdvancedSelectionSetting>, // per-group color overrides
    focus: bool,
    remove: bool,
    matcher: Regex,              // rule regex, or the escaped text for plain-text rules
}

#[derive(Clone, serde::Serialize)]
struct Payload {
    id: u64,
    message: String,
    matched: bool,
    rawline: Option<String>,
    removed_line: bool,
    /// Reception time in milliseconds since the Unix epoch; `None` for lines read from a
    /// loaded file, whose real time is unknown.
    timestamp: Option<u64>,
    /// Marker line inserted by the user to delimit a part of the log, see [`marker_payload`].
    marker: bool,
    /// Text sent to the serial port by the user, see [`sent_payload`].
    sent: bool,
}

/// Marker line: shown as is, not processed by the highlight rules, and listed in the focus panel
/// too so it delimits the focus lines as well.
fn marker_payload(text: String, id: u64, timestamp: Option<u64>) -> Payload {
    Payload {
        id,
        message: html_escape(&text),
        matched: true,
        rawline: Some(text),
        removed_line: false,
        timestamp,
        marker: true,
        sent: false,
    }
}

/// Prefix of the line recording a text sent to the serial port, e.g. `>> AT+RST`.
const SENT_PREFIX: &str = ">> ";

/// Line recording a text sent to the serial port (`line` includes [`SENT_PREFIX`]): shown as
/// is, not processed by the highlight rules, and listed in the focus panel too so the focus
/// lines can be read against the commands sent.
fn sent_payload(line: String, id: u64, timestamp: Option<u64>) -> Payload {
    Payload {
        id,
        message: html_escape(&line),
        matched: true,
        rawline: Some(line),
        removed_line: false,
        timestamp,
        marker: false,
        sent: true,
    }
}

/// Current time in milliseconds since the Unix epoch, used as a line reception time.
fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Pairs every line with the same reception time, for [`process_batch`].
fn with_timestamp(lines: Vec<String>, timestamp: Option<u64>) -> Vec<(String, Option<u64>)> {
    lines.into_iter().map(|line| (line, timestamp)).collect()
}

/// Emits a KazeSerial system message as a regular `serial-data` event.
/// These appear in the log with format `[HH:MM:SS] KazeSerial: {msg}`, in local time like the
/// timestamp column: the time is the reception time of the line.
/// The message is processed through the current highlight rules like any other line.
async fn emit_system_msg(app: &AppHandle<impl Runtime>, msg: String) {
    let timestamp = now_ms();
    let raw = format!("[{}] KazeSerial: {}", log_file::format_timestamp(timestamp, "HH:mm:ss"), msg);
    let payload = process_one(app, raw, Some(timestamp)).await;
    publish_one(app, payload).await;
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SerialPortEntry {
    port_name: String,
    device_label: String,
}

#[derive(Clone)]
struct AppState {
    serial_connection: Arc<Mutex<Option<Box<dyn SerialPort>>>>,
    /// Clone of the open serial port used to send to it, so a send does not wait for the read
    /// loop, which holds `serial_connection` across blocking reads.
    serial_writer: Arc<Mutex<Option<Box<dyn SerialPort>>>>,
    /// Replaced as a whole by `set_highlights`, so each line only clones the `Arc`.
    highlights: Arc<Mutex<Arc<Vec<HighlightSettings>>>>,
    /// Groups of the Highlight tab with their rules, as sent by `set_highlights`, for the MCP
    /// `get_highlights` tool. The processing only uses the flat `highlights`.
    highlight_groups: Arc<std::sync::Mutex<Vec<mcp::HighlightGroup>>>,
    message_id_counter: Arc<AtomicU64>,
    /// Number of the last marker inserted, so markers are numbered 1, 2, 3...
    marker_counter: Arc<AtomicU64>,
    /// Automatic save of the serial log to files
    log_files: Arc<std::sync::Mutex<LogFiles>>,
    file_watch_active: Arc<AtomicBool>,
    /// Incremented by every Follow / Stop of a file, so a follow loop stops when its session has
    /// been replaced or stopped.
    file_watch_session: Arc<AtomicU64>,
    /// Every emitted line is recorded here so the MCP server can serve the same
    /// log the user sees. The webview state is no longer the only copy.
    log_store: Arc<LogStore>,
    /// Lock-free mirror of `serial_connection.is_some()`. Reading the connection
    /// itself would contend with the read loop, which holds it across blocking reads.
    serial_connected: Arc<AtomicBool>,
    /// Incremented by every open / close of the serial port, so a read loop waiting to
    /// reconnect stops when its session has been replaced or closed.
    serial_session: Arc<AtomicU64>,
    mcp_server: Arc<Mutex<Option<mcp::McpServerHandle>>>,
    /// Signaled when the window sends its highlight rules, so an MCP tool that asked the
    /// window to change them knows when they apply.
    highlights_updated: Arc<Notify>,
    /// Held while the log store is changed and the change emitted, so the window receives the
    /// changes in the order of the store, see [`refresh`].
    publish_lock: Arc<Mutex<()>>,
}

impl AppState {
    fn new() -> Self {
        Self {
            serial_connection: Arc::new(Mutex::new(None)),
            serial_writer: Arc::new(Mutex::new(None)),
            highlights: Default::default(),
            highlight_groups: Default::default(),
            message_id_counter: Arc::new(AtomicU64::new(1)),
            marker_counter: Arc::new(AtomicU64::new(0)),
            // Default folder set in `setup`, once the paths are known
            log_files: Arc::new(std::sync::Mutex::new(LogFiles::new(std::path::PathBuf::new()))),
            file_watch_active: Arc::new(AtomicBool::new(false)),
            file_watch_session: Arc::new(AtomicU64::new(0)),
            log_store: Arc::new(LogStore::new()),
            serial_connected: Arc::new(AtomicBool::new(false)),
            serial_session: Arc::new(AtomicU64::new(0)),
            mcp_server: Arc::new(Mutex::new(None)),
            highlights_updated: Arc::new(Notify::new()),
            publish_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Called when the logs are cleared: the next marker is numbered 1 again.
    fn reset_markers(&self) {
        self.marker_counter.store(0, Ordering::SeqCst);
    }

    /// Next numbered marker line (`----- MARK 1 -----`), with a new line id.
    fn next_marker(&self, timestamp: Option<u64>) -> Payload {
        let number = self.marker_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let id = self.message_id_counter.fetch_add(1, Ordering::SeqCst);
        marker_payload(format!("----- MARK {} -----", number), id, timestamp)
    }
}

/// Derives a store record from an emitted payload. `rawline` carries the untouched
/// line whenever a highlight rule rewrote `message`, so it wins when present —
/// MCP consumers must never receive the HTML-decorated variant.
fn record_of(payload: &Payload) -> LogRecord {
    LogRecord {
        id: payload.id,
        text: payload
            .rawline
            .clone()
            .unwrap_or_else(|| payload.message.clone()),
        focus: payload.matched,
        removed: payload.removed_line,
        timestamp: payload.timestamp,
        marker: payload.marker,
        sent: payload.sent,
    }
}

/// Records a batch and emits it as a full replacement of the webview's log list.
async fn publish_replace(app: &AppHandle<impl Runtime>, results: Vec<Payload>) {
    let state = app.state::<AppState>();
    let _publishing = state.publish_lock.lock().await;
    replace_and_emit(app, results).await;
}

/// [`publish_replace`], for a caller already holding the publication lock.
async fn replace_and_emit(app: &AppHandle<impl Runtime>, results: Vec<Payload>) {
    let records: Vec<LogRecord> = results.iter().map(record_of).collect();
    app.state::<AppState>().log_store.replace(records).await;

    let focus: Vec<Payload> = results.iter().filter(|p| p.matched).cloned().collect();
    let _ = app.emit("serial-datas", results);
    let _ = app.emit("serial-datas-focus", focus);
}

/// Records a batch and emits it as an append to the webview's log list.
async fn publish_append(app: &AppHandle<impl Runtime>, results: Vec<Payload>) {
    let state = app.state::<AppState>();
    let _publishing = state.publish_lock.lock().await;
    let records: Vec<LogRecord> = results.iter().map(record_of).collect();
    state.log_store.append(records).await;

    let focus: Vec<Payload> = results.iter().filter(|p| p.matched).cloned().collect();
    let _ = app.emit("serial-datas-append", results);
    let _ = app.emit("serial-datas-focus-append", focus);
}

/// Records a single line, writes it to the log file and emits it as a `serial-data` event.
/// Used for the lines received from the serial port, system messages and markers appended at
/// the end of the log, which are exactly the lines saved to [log files](log_file).
async fn publish_one(app: &AppHandle<impl Runtime>, payload: Payload) {
    let state = app.state::<AppState>();
    let publishing = state.publish_lock.lock().await;
    let record = record_of(&payload);
    let log_file_error = state
        .log_files
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .write(&record.text, payload.timestamp);
    state.log_store.append(vec![record]).await;
    let _ = app.emit("serial-data", payload);
    // Released before the error message, which is published too
    drop(publishing);
    // Not written to the file: writing is paused after a failure
    if let Some(error) = log_file_error {
        Box::pin(emit_system_msg(app, format!("Log file error: {}", error))).await;
    }
}

/// Processes `lines` and their reception times through the current highlight rules, in parallel.
async fn process_batch(app: &AppHandle<impl Runtime>, lines: Vec<(String, Option<u64>)>) -> Vec<Payload> {
    let state = app.state::<AppState>();
    let highlights_vec = state.highlights.lock().await.clone();
    let start_id = state
        .message_id_counter
        .fetch_add(lines.len() as u64, Ordering::SeqCst);

    lines
        .into_par_iter()
        .enumerate()
        .map(|(i, (line, timestamp))| process_line(line, &highlights_vec, start_id + i as u64, timestamp))
        .collect()
}

fn default_true() -> bool { true }

/// Parses a comma-separated list of positive capture group indices (e.g. "1,2,3"),
/// deduplicating and discarding invalid entries.
fn parse_custom_groups(custom_select: &str) -> Vec<usize> {
    let mut seen = HashSet::new();
    custom_select
        .split(',')
        .filter_map(|part| part.trim().parse::<usize>().ok())
        .filter(|idx| *idx > 0)
        .filter(|idx| seen.insert(*idx))
        .collect()
}

/// Merges overlapping byte-range spans and removes empty ones.
fn normalize_spans(mut spans: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    spans.retain(|(start, end)| start < end);
    spans.sort_by_key(|(start, end)| (*start, *end));

    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in spans {
        if let Some(last) = merged.last_mut() {
            if start <= last.1 {
                if end > last.1 {
                    last.1 = end;
                }
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

/// Collects the byte ranges (relative to the whole match start) for the requested capture groups.
fn collect_selected_group_spans(
    captures: &regex::Captures<'_>,
    selected_groups: &[usize],
) -> Vec<(usize, usize)> {
    let Some(whole_match) = captures.get(0) else {
        return Vec::new();
    };
    let match_start = whole_match.start();

    let mut spans: Vec<(usize, usize)> = Vec::new();
    for group_idx in selected_groups {
        if let Some(group_match) = captures.get(*group_idx) {
            if group_match.start() >= match_start && group_match.end() <= whole_match.end() {
                spans.push((
                    group_match.start() - match_start,
                    group_match.end() - match_start,
                ));
            }
        }
    }
    normalize_spans(spans)
}

/// Collects non-overlapping colored spans from all advanced selections. Spans are sorted
/// by (start, end) and one overlapping an already kept span is skipped.
fn collect_advanced_colored_spans<'a>(
    captures: &regex::Captures<'_>,
    advanced_custom: &'a [AdvancedSelectionSetting],
) -> Vec<ColoredSpan<'a>> {
    let mut colored_spans: Vec<ColoredSpan> = Vec::new();

    for selection in advanced_custom {
        let spans = collect_selected_group_spans(captures, &selection.custom_groups);
        for (start, end) in spans {
            colored_spans.push(ColoredSpan {
                start,
                end,
                color: &selection.color,
            });
        }
    }

    colored_spans.sort_by_key(|span| (span.start, span.end));

    let mut resolved: Vec<ColoredSpan> = Vec::new();
    for span in colored_spans {
        if let Some(last) = resolved.last() {
            if span.start < last.end {
                continue;
            }
        }
        resolved.push(span);
    }

    resolved
}

/// Collects the union of all group indices across all advanced selections (for removal).
fn collect_advanced_groups_for_remove(advanced_custom: &[AdvancedSelectionSetting]) -> Vec<usize> {
    let mut seen = HashSet::new();
    let mut groups: Vec<usize> = Vec::new();

    for selection in advanced_custom {
        for group in &selection.custom_groups {
            if seen.insert(*group) {
                groups.push(*group);
            }
        }
    }

    groups
}

/// Byte ranges of `text` a `remove` rule deletes: the selected capture groups in custom
/// mode (the whole match when none of them matched), the whole matches otherwise.
fn removal_spans(hl: &HighlightSettings, text: &str) -> Vec<(usize, usize)> {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    if hl.select_mode == HighlightSelectMode::Custom {
        let groups = collect_advanced_groups_for_remove(&hl.advanced_custom);
        for captures in hl.matcher.captures_iter(text) {
            let Some(whole_match) = captures.get(0) else { continue };
            let selected = collect_selected_group_spans(&captures, &groups);
            if selected.is_empty() {
                spans.push((whole_match.start(), whole_match.end()));
            } else {
                let offset = whole_match.start();
                spans.extend(selected.into_iter().map(|(start, end)| (offset + start, offset + end)));
            }
        }
    } else {
        spans.extend(hl.matcher.find_iter(text).map(|m| (m.start(), m.end())));
    }
    normalize_spans(spans)
}

/// Byte ranges of `text` a highlight rule colors, with their color: the selected capture
/// groups in custom mode (the whole match when none of them matched), the whole matches otherwise.
fn colored_spans<'a>(hl: &'a HighlightSettings, text: &str) -> Vec<ColoredSpan<'a>> {
    let mut spans: Vec<ColoredSpan> = Vec::new();
    if hl.select_mode == HighlightSelectMode::Custom {
        for captures in hl.matcher.captures_iter(text) {
            let Some(whole_match) = captures.get(0) else { continue };
            let offset = whole_match.start();
            let selected = collect_advanced_colored_spans(&captures, &hl.advanced_custom);
            if selected.is_empty() {
                spans.push(ColoredSpan { start: whole_match.start(), end: whole_match.end(), color: &hl.color });
            } else {
                spans.extend(selected.into_iter().map(|span| ColoredSpan {
                    start: offset + span.start,
                    end: offset + span.end,
                    ..span
                }));
            }
        }
    } else {
        spans.extend(hl.matcher.find_iter(text).map(|m| ColoredSpan {
            start: m.start(),
            end: m.end(),
            color: &hl.color,
        }));
    }
    spans
}

/// Escapes the characters that have a meaning in HTML text and attribute values. Line breaks
/// become spaces: a line is shown on a single row of fixed height, which a break would overflow
/// (the HTML parser turns a lone `\r` into a break too). Spaces keep the text offsets unchanged.
fn html_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\r' | '\n' => escaped.push(' '),
            _ => escaped.push(c),
        }
    }
    escaped
}

/// A log line being processed: the text left by `remove` rules and the color of each byte.
/// Rules only ever see this raw text, never HTML; the markup is built once by [`Self::to_html`].
struct StyledLine<'a> {
    text: String,
    /// Color of each byte of `text`. A later rule overrides an earlier one.
    colors: Vec<Option<&'a str>>,
}

impl<'a> StyledLine<'a> {
    fn new(text: String) -> Self {
        let colors = vec![None; text.len()];
        Self { text, colors }
    }

    fn color(&mut self, span: &ColoredSpan<'a>) {
        for color in &mut self.colors[span.start..span.end] {
            *color = Some(span.color);
        }
    }

    /// Deletes sorted, non-overlapping byte ranges, with their colors.
    fn remove(&mut self, spans: &[(usize, usize)]) {
        let mut text = String::with_capacity(self.text.len());
        let mut colors = Vec::with_capacity(self.colors.len());
        let mut cursor = 0usize;
        for &(start, end) in spans.iter().chain(std::iter::once(&(self.text.len(), self.text.len()))) {
            text.push_str(&self.text[cursor..start]);
            colors.extend_from_slice(&self.colors[cursor..start]);
            cursor = end;
        }
        self.text = text;
        self.colors = colors;
    }

    fn clear(&mut self) {
        self.remove(&[(0, self.text.len())]);
    }

    /// Escaped HTML with one `<span>` per run of same-colored text.
    fn to_html(&self) -> String {
        let mut html = String::with_capacity(self.text.len());
        let mut current: Option<&str> = None;
        let mut run_start = 0usize;
        let flush = |html: &mut String, color: Option<&str>, run: &str| {
            if run.is_empty() {
                return;
            }
            match color {
                Some(color) => {
                    html.push_str(&format!("<span style=\"color:{};\">", html_escape(color)));
                    html.push_str(&html_escape(run));
                    html.push_str("</span>");
                }
                None => html.push_str(&html_escape(run)),
            }
        };
        for (index, _) in self.text.char_indices() {
            let color = self.colors[index];
            if color != current {
                flush(&mut html, current, &self.text[run_start..index]);
                current = color;
                run_start = index;
            }
        }
        flush(&mut html, current, &self.text[run_start..]);
        html
    }
}

/// Applies all highlight rules to a single raw log line and returns the processed [`Payload`].
/// This function is pure (no I/O, no locking) so it can safely be called from rayon threads.
///
/// Rules are applied in order on the raw text: a `remove` rule changes the text later rules
/// see, a whole-line `remove` stops processing. The HTML message is built at the end, with
/// the log text escaped so it can never be interpreted as markup.
fn process_line(
    input_line: String,
    highlights_vec: &[HighlightSettings],
    message_id: u64,
    timestamp: Option<u64>,
) -> Payload {
    let mut line = StyledLine::new(input_line.clone());
    let mut matched_for_focus = false;
    let mut any_rule_matched = false;
    let mut removed_line = false;

    for hl in highlights_vec {
        if !hl.matcher.is_match(&line.text) {
            continue;
        }
        any_rule_matched = true;

        if hl.remove {
            if hl.select_mode == HighlightSelectMode::WholeLine {
                line.clear();
                removed_line = true;
                break;
            }
            let spans = removal_spans(hl, &line.text);
            line.remove(&spans);
        } else if hl.select_mode == HighlightSelectMode::WholeLine {
            line.color(&ColoredSpan { start: 0, end: line.text.len(), color: &hl.color });
        } else {
            for span in colored_spans(hl, &line.text) {
                line.color(&span);
            }
        }

        if hl.focus {
            matched_for_focus = true;
        }
    }

    let message = line.to_html();
    // The frontend and the log store fall back to `message` when `rawline` is missing, so it
    // must be set whenever the message differs from the raw line (escaping included).
    let rawline = if any_rule_matched || message != input_line {
        Some(input_line)
    } else {
        None
    };
    Payload {
        id: message_id,
        message,
        matched: matched_for_focus,
        rawline,
        removed_line,
        timestamp,
        marker: false,
        sent: false,
    }
}

/// Processes a single line received at `timestamp` through the current highlight rules.
async fn process_one(app: &AppHandle<impl Runtime>, line: String, timestamp: Option<u64>) -> Payload {
    let state = app.state::<AppState>();
    let highlights = state.highlights.lock().await.clone();
    let message_id = state.message_id_counter.fetch_add(1, Ordering::SeqCst);
    process_line(line, &highlights, message_id, timestamp)
}

/// Replaces the whole log with generated `lines` (demo), which have no reception time.
#[tauri::command]
async fn add_logs_line(lines: Vec<String>, emitter: tauri::AppHandle) -> Result<(), String> {
    let results = process_batch(&emitter, with_timestamp(lines, None)).await;
    publish_replace(&emitter, results).await;
    Ok(())
}

/// Processes a recorded line again through `highlights`, keeping its id, reception time and
/// marker and sent flags.
fn reprocess(record: LogRecord, highlights: &[HighlightSettings]) -> Payload {
    if record.marker {
        marker_payload(record.text, record.id, record.timestamp)
    } else if record.sent {
        sent_payload(record.text, record.id, record.timestamp)
    } else {
        process_line(record.text, highlights, record.id, record.timestamp)
    }
}

/// Re-applies the current highlight rules to the whole log, when the Highlight tab changes a rule
/// (`refresh_logs` command) and for the MCP `add_highlight` tool. Lines keep their id, reception time and marker and sent flags.
///
/// The log store holds every line shown, so the lines are taken from it and processed in parallel
/// without the publication lock: lines keep being received meanwhile. Under the lock, the lines
/// published meanwhile are processed too and the result replaces the log, so no line received
/// during a Refresh is lost or shown twice.
async fn refresh(app: &AppHandle<impl Runtime>) {
    let state = app.state::<AppState>();
    let highlights = state.highlights.lock().await.clone();
    let mut processed: HashMap<u64, Payload> = state
        .log_store
        .map_records(LogRecord::clone)
        .await
        .into_par_iter()
        .map(|record| (record.id, reprocess(record, &highlights)))
        .collect();

    let _publishing = state.publish_lock.lock().await;
    let results = state
        .log_store
        .map_records(|record| {
            processed
                .remove(&record.id)
                .unwrap_or_else(|| reprocess(record.clone(), &highlights))
        })
        .await;
    replace_and_emit(app, results).await;
}

#[tauri::command]
async fn refresh_logs(app: tauri::AppHandle) -> Result<(), String> {
    refresh(&app).await;
    Ok(())
}

/// Appends a numbered marker line (`----- MARK 1 -----`) to delimit a part of the log, e.g. a
/// reproduction attempt.
#[tauri::command]
async fn add_marker(app: tauri::AppHandle, state: tauri::State<'_, AppState>) -> Result<(), String> {
    let payload = state.next_marker(Some(now_ms()));
    publish_one(&app, payload).await;
    Ok(())
}

/// Inserts a numbered marker line just above the line `before_id`, e.g. to mark where a problem
/// starts in an existing log. The marker is recorded in the log store and returned, not emitted:
/// the webview inserts it itself, in the main and focus lists. `timestamp` is the one of the line
/// above the marker, so the marker does not change which timestamps are shown.
#[tauri::command]
async fn insert_marker(
    before_id: u64,
    timestamp: Option<u64>,
    state: tauri::State<'_, AppState>,
) -> Result<Payload, String> {
    let payload = state.next_marker(timestamp);
    let _publishing = state.publish_lock.lock().await;
    state.log_store.insert_before(before_id, record_of(&payload)).await;
    Ok(payload)
}

/// Settings of the automatic save of the serial log, sent by the Config tab at launch and on
/// every change, see [`log_file`].
#[tauri::command]
fn set_log_file_settings(settings: LogFileSettings, state: tauri::State<'_, AppState>) {
    state
        .log_files
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .set_settings(settings);
}

/// Folder of the log files when none is chosen, shown in the Config tab.
#[tauri::command]
fn get_default_log_folder(state: tauri::State<'_, AppState>) -> String {
    state
        .log_files
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .default_folder()
        .to_string_lossy()
        .to_string()
}

#[tauri::command]
async fn append_logs_line(lines: Vec<String>, emitter: tauri::AppHandle) -> Result<(), String> {
    let results = process_batch(&emitter, with_timestamp(lines, Some(now_ms()))).await;
    publish_append(&emitter, results).await;
    Ok(())
}

/// Converts a rule received from the frontend into its processing form.
/// Returns `None` for a rule without text or whose regex does not compile, so the rule is skipped.
fn build_highlight_settings(elem: HighlightMessage) -> Option<HighlightSettings> {
    if elem.text.is_empty() {
        return None;
    }
    let pattern = if elem.is_regex {
        elem.text.clone()
    } else {
        regex::escape(&elem.text)
    };
    let matcher = match regex::RegexBuilder::new(&pattern)
        .case_insensitive(!elem.case_sensitive)
        .build()
    {
        Ok(reg) => reg,
        Err(err) => {
            println!("Failed to set regex: {}", err);
            return None;
        }
    };

    // Capture groups only exist in a regex
    let advanced_custom: Vec<AdvancedSelectionSetting> = if elem.is_regex && elem.select_mode == HighlightSelectMode::Custom {
        elem.advanced_selections
            .into_iter()
            .map(|selection| AdvancedSelectionSetting {
                color: selection.color,
                custom_groups: parse_custom_groups(&selection.custom_select),
            })
            .filter(|selection| !selection.custom_groups.is_empty())
            .collect()
    } else {
        Vec::new()
    };
    // Without any group selected, the rule colors its whole matches
    let select_mode = if elem.select_mode == HighlightSelectMode::Custom && advanced_custom.is_empty() {
        HighlightSelectMode::Match
    } else {
        elem.select_mode
    };

    Some(HighlightSettings {
        color: elem.color,
        select_mode,
        advanced_custom,
        focus: elem.focus && !elem.remove,
        remove: elem.remove,
        matcher,
    })
}

#[tauri::command]
async fn set_highlights(
    highlights: Vec<HighlightMessage>,
    groups: Vec<mcp::HighlightGroup>,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let hilights_settings: Vec<HighlightSettings> = highlights
        .into_iter()
        .filter_map(build_highlight_settings)
        .collect();
    *state.highlights.lock().await = Arc::new(hilights_settings);
    // Stored before the notification, so an MCP tool woken by it reads the new groups
    *state.highlight_groups.lock().unwrap_or_else(|e| e.into_inner()) = groups;
    state.highlights_updated.notify_waiters();
    Ok(())
}

#[tauri::command]
async fn list_ports() -> Result<Vec<SerialPortEntry>, String> {
    println!("Listing ports...");
    match serialport::available_ports() {
        Ok(ports) => {
            println!("Listing ports... {:?}", ports);
            Ok(ports
                .into_iter()
                .map(|p| {
                    let device_label = match p.port_type {
                        SerialPortType::UsbPort(info) => {
                            let mut label_parts: Vec<String> = Vec::new();

                            if let Some(manufacturer) = info.manufacturer {
                                if !manufacturer.trim().is_empty() {
                                    label_parts.push(manufacturer);
                                }
                            }
                            if let Some(product) = info.product {
                                if !product.trim().is_empty() {
                                    label_parts.push(product);
                                }
                            }

                            if label_parts.is_empty() {
                                format!("USB device {:04x}:{:04x}", info.vid, info.pid)
                            } else {
                                label_parts.join(" ")
                            }
                        }
                        SerialPortType::BluetoothPort => "Bluetooth serial device".to_string(),
                        SerialPortType::PciPort => "PCI serial device".to_string(),
                        SerialPortType::Unknown => "Serial device".to_string(),
                    };

                    SerialPortEntry {
                        port_name: p.port_name,
                        device_label,
                    }
                })
                .collect())
        }
        Err(e) => Err(format!("Failed to list ports: {}", e)),
    }
}

/// How long a read of the serial port waits for data. The port stays locked meanwhile, so it is
/// also how long a Disconnect may wait.
const SERIAL_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);

#[tauri::command]
async fn open_port(
    app: tauri::AppHandle,
    port_name: String,
    port_description: Option<String>,
    baud_rate: u32,
    // When the port is lost, wait for it to come back and reopen it instead of disconnecting
    auto_reconnect: Option<bool>,
) -> Result<(), String> {
    connect(&app, port_name, port_description, baud_rate, auto_reconnect.unwrap_or(false)).await
}

/// Opens the serial port and spawns the loop that reads it until Disconnect, publishing a line
/// for each line received and for each non-ASCII byte (as its hex value).
async fn connect(
    app: &AppHandle<impl Runtime>,
    port_name: String,
    port_description: Option<String>,
    baud_rate: u32,
    auto_reconnect: bool,
) -> Result<(), String> {
    let state = app.state::<AppState>();
    let session = state.serial_session.fetch_add(1, Ordering::SeqCst) + 1;
    match serialport::new(&port_name, baud_rate).timeout(SERIAL_READ_TIMEOUT).open() {
        Ok(port) => {
            set_serial_open(app, true, writer_of(port.as_ref())).await;
            *state.serial_connection.lock().await = Some(port);
            // A new connection starts a new log file; an automatic reconnection continues it
            state
                .log_files
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .start_session();
            state
                .log_store
                .set_source(LogSource::Serial {
                    port: port_name.clone(),
                    baud_rate,
                })
                .await;
            let desc = port_description.unwrap_or_default();
            emit_system_msg(
                app,
                format!("Connection to {} ({}) established", port_name, desc),
            ).await;
            let serial = state.serial_connection.clone();
            let app_handle = app.clone();
            let mut port_name_loop = port_name.clone();
            // To find the device again if it comes back under another name
            let identity = available_port_identities()
                .into_iter()
                .find(|(name, _)| *name == port_name)
                .and_then(|(_, identity)| identity);
            tokio::spawn(async move {
                let mut splitter = SerialSplitter::default();
                let mut buffer = [0u8; 4096];
                loop {
                    let mut lock = serial.lock().await;
                    let Some(port) = lock.as_mut() else {
                        break;
                    };
                    // Blocks until data arrives or the timeout: tokio moves its other tasks off
                    // this thread meanwhile
                    match tokio::task::block_in_place(|| port.read(&mut buffer)) {
                        Ok(count) => {
                            for &byte in &buffer[..count] {
                                if !byte.is_ascii() {
                                    let message_id = app_handle.state::<AppState>().message_id_counter.fetch_add(1, Ordering::SeqCst);
                                    publish_one(
                                        &app_handle,
                                        Payload {
                                            id: message_id,
                                            message: format!("{:#04x} ", byte),
                                            matched: false,
                                            rawline: None,
                                            removed_line: false,
                                            timestamp: Some(now_ms()),
                                            marker: false,
                                            sent: false,
                                        },
                                    ).await;
                                    continue;
                                }
                                if let Some(line) = splitter.push(byte) {
                                    let line = String::from_utf8_lossy(&line).to_string();
                                    let cur_payload = process_one(&app_handle, line, Some(now_ms())).await;
                                    publish_one(&app_handle, cur_payload).await;
                                }
                            }
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                        Err(_) => {
                            set_serial_open(&app_handle, false, None).await;
                            if !auto_reconnect {
                                emit_system_msg(
                                    &app_handle,
                                    format!("Connection to {} lost", port_name_loop),
                                ).await;
                                let _ = app_handle.emit("serial-disconnected", ());
                                break;
                            }
                            // Release the dead port, then wait for the device to come back
                            *lock = None;
                            drop(lock);
                            splitter = SerialSplitter::default();
                            emit_system_msg(
                                &app_handle,
                                format!("Connection to {} lost, waiting for it to come back", port_name_loop),
                            ).await;
                            let _ = app_handle.emit("serial-reconnecting", ());
                            let Some(new_name) =
                                wait_for_port(&app_handle, &port_name_loop, identity.as_ref(), baud_rate, session).await
                            else {
                                break;
                            };
                            if new_name == port_name_loop {
                                emit_system_msg(
                                    &app_handle,
                                    format!("Connection to {} re-established", port_name_loop),
                                ).await;
                            } else {
                                emit_system_msg(
                                    &app_handle,
                                    format!("Connection to {} re-established as {}", port_name_loop, new_name),
                                ).await;
                                app_handle
                                    .state::<AppState>()
                                    .log_store
                                    .set_source(LogSource::Serial { port: new_name.clone(), baud_rate })
                                    .await;
                                port_name_loop = new_name;
                            }
                            // Carries the port name, so the Serial tab selects it if it changed
                            let _ = app_handle.emit("serial-reconnected", port_name_loop.clone());
                        }
                    }
                }
            });
            Ok(())
        }
        Err(e) => {
            emit_system_msg(app, format!("Connection failed: {}", e)).await;
            Err(format!("Failed to open port: {}", e))
        }
    }
}

/// USB identity of a serial port. A USB device reset while its port is still open often comes
/// back under another name (`/dev/ttyACM0` -> `/dev/ttyACM1`), so it is found again by identity.
#[derive(Clone, Debug, PartialEq)]
struct UsbIdentity {
    vid: u16,
    pid: u16,
    serial_number: Option<String>,
}

/// Available ports with their USB identity (`None` for non-USB ports).
fn available_port_identities() -> Vec<(String, Option<UsbIdentity>)> {
    serialport::available_ports()
        .unwrap_or_default()
        .into_iter()
        .map(|p| {
            let identity = match p.port_type {
                SerialPortType::UsbPort(info) => Some(UsbIdentity {
                    vid: info.vid,
                    pid: info.pid,
                    serial_number: info.serial_number,
                }),
                _ => None,
            };
            (p.port_name, identity)
        })
        .collect()
}

/// Port to reopen after `original` was lost, among the `available` ports:
/// - without USB identity, `original` itself (it may not be listed, e.g. a pseudo terminal);
/// - with a serial number, the port of the same device, whatever its name;
/// - without serial number, `original` if it is that device again, otherwise the only port with the
///   same VID/PID: when there are several, the device cannot be told apart, so none is chosen.
fn find_reconnect_port(
    original: &str,
    identity: Option<&UsbIdentity>,
    available: &[(String, Option<UsbIdentity>)],
) -> Option<String> {
    let Some(identity) = identity else {
        return Some(original.to_string());
    };
    let candidates: Vec<&String> = available
        .iter()
        .filter(|(_, port)| {
            port.as_ref().is_some_and(|port| {
                port.vid == identity.vid
                    && port.pid == identity.pid
                    && (identity.serial_number.is_none() || port.serial_number == identity.serial_number)
            })
        })
        .map(|(name, _)| name)
        .collect();
    if candidates.iter().any(|name| *name == original) {
        return Some(original.to_string());
    }
    if identity.serial_number.is_some() || candidates.len() == 1 {
        return candidates.first().map(|name| name.to_string());
    }
    None
}

/// Tries every 500 ms to reopen the port lost under `port_name`, found again by its USB identity
/// when it has one. Returns the name it was reopened under, or `None` if the session was closed or
/// replaced meanwhile (Disconnect, or a new Connect).
async fn wait_for_port(
    app: &AppHandle<impl Runtime>,
    port_name: &str,
    identity: Option<&UsbIdentity>,
    baud_rate: u32,
    session: u64,
) -> Option<String> {
    let state = app.state::<AppState>();
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        if state.serial_session.load(Ordering::SeqCst) != session {
            return None;
        }
        let Some(name) = find_reconnect_port(port_name, identity, &available_port_identities()) else {
            continue;
        };
        if let Ok(port) = serialport::new(&name, baud_rate).timeout(SERIAL_READ_TIMEOUT).open() {
            let mut connection = state.serial_connection.lock().await;
            // Checked again under the lock: a Disconnect may have happened while opening
            if state.serial_session.load(Ordering::SeqCst) != session {
                return None;
            }
            set_serial_open(app, true, writer_of(port.as_ref())).await;
            *connection = Some(port);
            return Some(name);
        }
    }
}

#[tauri::command]
async fn close_port(app: tauri::AppHandle, state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.serial_session.fetch_add(1, Ordering::SeqCst);
    *state.serial_connection.lock().await = None;
    set_serial_open(&app, false, None).await;
    emit_system_msg(&app, "Connection closed".to_string()).await;
    Ok(())
}

/// Clone of the open `port` to send to it, see [`AppState::serial_writer`]. Without it, the
/// port is still read but sending fails.
fn writer_of(port: &dyn SerialPort) -> Option<Box<dyn SerialPort>> {
    port.try_clone()
        .inspect_err(|e| eprintln!("Unable to clone the serial port to send to it: {}", e))
        .ok()
}

/// Records whether the serial port is open, with the `writer` to send to it, and emits
/// `serial-connection` so the window enables its send bar only while the port is open.
async fn set_serial_open(app: &AppHandle<impl Runtime>, open: bool, writer: Option<Box<dyn SerialPort>>) {
    let state = app.state::<AppState>();
    *state.serial_writer.lock().await = writer;
    state.serial_connected.store(open, Ordering::SeqCst);
    let _ = app.emit("serial-connection", open);
}

/// Line ending appended to a text sent to the serial port.
#[derive(Clone, Copy, Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum LineEnding {
    None,
    Lf,
    Cr,
    Crlf,
}

impl LineEnding {
    fn bytes(self) -> &'static [u8] {
        match self {
            LineEnding::None => b"",
            LineEnding::Lf => b"\n",
            LineEnding::Cr => b"\r",
            LineEnding::Crlf => b"\r\n",
        }
    }
}

/// Sends `text` followed by `line_ending` to the serial port. The text is appended to the log
/// first, as a sent line (see [`sent_payload`]), so the reply of the device comes after it.
/// A failure is also reported in the log, as a system message.
#[tauri::command]
async fn send_serial(
    text: String,
    line_ending: LineEnding,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let result = write_serial(&app, &state, text, line_ending).await;
    if let Err(error) = &result {
        emit_system_msg(&app, format!("Send failed: {}", error)).await;
    }
    result
}

async fn write_serial(
    app: &AppHandle<impl Runtime>,
    state: &AppState,
    text: String,
    line_ending: LineEnding,
) -> Result<(), String> {
    if state.serial_writer.lock().await.is_none() {
        return Err("not connected".to_string());
    }
    let id = state.message_id_counter.fetch_add(1, Ordering::SeqCst);
    publish_one(app, sent_payload(format!("{}{}", SENT_PREFIX, text), id, Some(now_ms()))).await;

    let mut bytes = text.into_bytes();
    bytes.extend_from_slice(line_ending.bytes());
    let writer = state.serial_writer.clone();
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let mut writer = writer.blocking_lock();
        let port = writer.as_mut().ok_or_else(|| "not connected".to_string())?;
        port.write_all(&bytes)
            .and_then(|_| port.flush())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Clears the log store when the user clears the main log, so MCP clients see the same log.
/// Unlike the MCP `clear_logs` tool, it does not emit `logs-cleared`: the window already
/// cleared what the user asked for.
#[tauri::command]
async fn clear_logs(state: tauri::State<'_, AppState>) -> Result<(), String> {
    let _publishing = state.publish_lock.lock().await;
    state.log_store.clear().await;
    state.reset_markers();
    Ok(())
}

/// Removes the lines above the line `before_id` from the log store when the user removes them
/// from the main log, so MCP clients see the same log. Like [`clear_logs`], it emits nothing: the
/// window already removed them.
#[tauri::command]
async fn clear_logs_before(before_id: u64, state: tauri::State<'_, AppState>) -> Result<(), String> {
    let _publishing = state.publish_lock.lock().await;
    state.log_store.remove_before(before_id).await;
    Ok(())
}

/// Opens a file once: its lines replace the logs. Decoded and split like a followed file,
/// except that the last line is kept even without a trailing newline.
#[tauri::command]
async fn open_file(
    path: String,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    let mut splitter = TailSplitter::default();
    let mut lines = splitter.feed(&String::from_utf8_lossy(&bytes));
    lines.extend(splitter.finish());

    state.log_store.set_source(LogSource::File { path }).await;
    // The real reception time of a file's lines is unknown
    let results = process_batch(&app, with_timestamp(lines, None)).await;
    publish_replace(&app, results).await;
    Ok(())
}

#[tauri::command]
async fn watch_file(path: String, app: tauri::AppHandle) -> Result<(), String> {
    follow_file(&app, path).await
}

/// Replaces the logs with the lines of the file at `path`, then appends the lines added to it,
/// until Stop or another Follow.
async fn follow_file(app: &AppHandle<impl Runtime>, path: String) -> Result<(), String> {
    let state = app.state::<AppState>();
    // Stops the file currently followed, if any
    let session = state.file_watch_session.fetch_add(1, Ordering::SeqCst) + 1;

    // Read initial content and track the byte position actually consumed
    let bytes = std::fs::read(&path).map_err(|e| {
        state.file_watch_active.store(false, Ordering::SeqCst);
        e.to_string()
    })?;
    state.file_watch_active.store(true, Ordering::SeqCst);
    let (content, consumed) = decode_utf8(&bytes);
    let mut splitter = TailSplitter::default();
    let lines = splitter.feed(&content);

    state
        .log_store
        .set_source(LogSource::FileWatch { path: path.clone() })
        .await;

    // Emit initial batch (replaces current logs); its reception time is unknown
    let results = process_batch(app, with_timestamp(lines, None)).await;
    publish_replace(app, results).await;

    let app_handle = app.clone();

    tokio::spawn(async move {
        let mut last_size = consumed as u64;

        loop {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;

            if app_handle.state::<AppState>().file_watch_session.load(Ordering::SeqCst) != session {
                break;
            }

            let metadata = match std::fs::metadata(&path) {
                Ok(m) => m,
                Err(_) => break,
            };
            let new_size = metadata.len();

            if new_size > last_size {
                use std::io::{Read, Seek, SeekFrom};
                let mut bytes = Vec::new();
                let read = std::fs::File::open(&path).and_then(|mut file| {
                    file.seek(SeekFrom::Start(last_size))?;
                    file.read_to_end(&mut bytes)
                });
                if read.is_err() {
                    continue;
                }
                let (text, consumed) = decode_utf8(&bytes);
                last_size += consumed as u64;

                let new_lines = splitter.feed(&text);
                if !new_lines.is_empty() {
                    let results = process_batch(&app_handle, with_timestamp(new_lines, Some(now_ms()))).await;
                    publish_append(&app_handle, results).await;
                }
            } else if new_size < last_size {
                // File truncated/rotated — restart from beginning
                last_size = 0;
                splitter = TailSplitter::default();
            }
        }

        let state = app_handle.state::<AppState>();
        // Replaced by another Follow, which reports its own state
        if state.file_watch_session.load(Ordering::SeqCst) != session && state.file_watch_active.load(Ordering::SeqCst) {
            return;
        }
        state.file_watch_active.store(false, Ordering::SeqCst);
        state.log_store.clear_source_if_watching(&path).await;
        let _ = app_handle.emit("file-watch-stopped", ());
    });

    Ok(())
}

#[tauri::command]
async fn stop_file_watch(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.file_watch_session.fetch_add(1, Ordering::SeqCst);
    state.file_watch_active.store(false, Ordering::SeqCst);
    Ok(())
}

/// Reported to the UI so it can display the URL to hand to an agent.
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct McpStatus {
    running: bool,
    url: Option<String>,
    port: Option<u16>,
}

impl McpStatus {
    fn of(server: Option<&mcp::McpServerHandle>) -> Self {
        Self {
            running: server.is_some(),
            url: server.map(|server| server.url()),
            port: server.map(|server| server.addr.port()),
        }
    }
}

/// Starts the MCP server on loopback unless one is already running, in which case the
/// existing one is reported as-is rather than rebound. `port` 0 picks a free port.
async fn ensure_mcp_server(app: &tauri::AppHandle, port: u16) -> Result<McpStatus, String> {
    let state = app.state::<AppState>();
    let mut slot = state.mcp_server.lock().await;

    if let Some(existing) = slot.as_ref() {
        return Ok(McpStatus::of(Some(existing)));
    }

    let handle = mcp::start(
        port,
        state.log_store.clone(),
        state.serial_connected.clone(),
        state.file_watch_active.clone(),
        app.clone(),
    )
    .await?;

    let status = McpStatus::of(Some(&handle));
    let url = handle.url();
    *slot = Some(handle);
    // Released before emitting: emit_system_msg records into the log store, and
    // holding this lock across it serves no purpose.
    drop(slot);

    emit_system_msg(app, format!("MCP server listening on {}", url)).await;
    Ok(status)
}

#[tauri::command]
async fn start_mcp_server(port: Option<u16>, app: tauri::AppHandle) -> Result<McpStatus, String> {
    ensure_mcp_server(&app, port.unwrap_or(DEFAULT_MCP_PORT)).await
}

#[tauri::command]
async fn stop_mcp_server(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<McpStatus, String> {
    if let Some(handle) = state.mcp_server.lock().await.take() {
        handle.stop();
        emit_system_msg(&app, "MCP server stopped".to_string()).await;
    }
    Ok(McpStatus::of(None))
}

#[tauri::command]
async fn get_mcp_status(state: tauri::State<'_, AppState>) -> Result<McpStatus, String> {
    Ok(McpStatus::of(state.mcp_server.lock().await.as_ref()))
}

fn create_config_dir(app: &mut tauri::App) {
    match fs::create_dir_all(app.path().app_config_dir().unwrap()) {
        Ok(_) => {}
        Err(err) => {
            println!("Unable to create dir  {}", err);
        }
    };
}

/// Under Wayland, tao draws the title bar as a GTK header bar inside a `.titlebar` event
/// box, which themes such as Yaru make 46px tall. Shrink its padding and buttons, above
/// the theme's priority, and stop it reserving room for a subtitle it never shows.
#[cfg(target_os = "linux")]
fn compact_title_bar<R: Runtime>(window: &tauri::WebviewWindow<R>) {
    use gtk::prelude::*;

    let header = window
        .gtk_window()
        .ok()
        .and_then(|gtk_window| gtk_window.titlebar())
        .and_then(|titlebar| titlebar.downcast::<gtk::Bin>().ok())
        .and_then(|event_box| event_box.child())
        .and_then(|child| child.downcast::<gtk::HeaderBar>().ok());
    if let Some(header) = header {
        header.set_has_subtitle(false);
    }

    const CSS: &[u8] = b"
        .titlebar > headerbar {
            min-height: 0;
            padding: 1px 4px;
        }
        .titlebar > headerbar button.titlebutton,
        .titlebar > headerbar separator.titlebutton {
            min-height: 20px;
            min-width: 20px;
            margin-top: 0;
            margin-bottom: 0;
            padding: 0;
        }
    ";
    let provider = gtk::CssProvider::new();
    if let Err(err) = provider.load_from_data(CSS) {
        println!("Unable to load title bar style: {}", err);
        return;
    }
    if let Some(screen) = gtk::gdk::Screen::default() {
        gtk::StyleContext::add_provider_for_screen(
            &screen,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

/// Default MCP port. Picked to be memorable and outside the ephemeral range;
/// the UI can request another one, and 0 asks the OS for any free port.
const DEFAULT_MCP_PORT: u16 = 9339;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_opener::init());

    builder
        .setup(|app| {
            create_config_dir(app);
            #[cfg(target_os = "linux")]
            if let Some(window) = app.get_webview_window("main") {
                compact_title_bar(&window);
            }

            // Default log file folder: in the user data folder, named after the application
            // rather than its identifier
            if let Ok(data_dir) = app.path().data_dir() {
                app.state::<AppState>()
                    .log_files
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .set_default_folder(data_dir.join("KazeSerial").join("logs"));
            }

            // `KAZESERIAL_MCP_PORT` starts the MCP server at launch, so an agent-driven
            // session does not require clicking the toolbar button first. Use 0 to let
            // the OS pick a free port; the chosen URL is printed into the log.
            if let Some(port) = std::env::var("KAZESERIAL_MCP_PORT")
                .ok()
                .and_then(|value| value.parse::<u16>().ok())
            {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(err) = ensure_mcp_server(&handle, port).await {
                        println!("Failed to start MCP server on port {}: {}", port, err);
                    }
                });
            }
            Ok(())
        })
        .manage(AppState::new())
        .invoke_handler(tauri::generate_handler![
            list_ports,
            open_port,
            close_port,
            send_serial,
            set_highlights,
            add_logs_line,
            append_logs_line,
            refresh_logs,
            clear_logs,
            clear_logs_before,
            add_marker,
            insert_marker,
            set_log_file_settings,
            get_default_log_folder,
            open_file,
            watch_file,
            stop_file_watch,
            start_mcp_server,
            stop_mcp_server,
            get_mcp_status
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod reconnect_tests {
    use super::*;

    fn usb(vid: u16, pid: u16, serial: Option<&str>) -> Option<UsbIdentity> {
        Some(UsbIdentity { vid, pid, serial_number: serial.map(str::to_string) })
    }

    fn port(name: &str, identity: Option<UsbIdentity>) -> (String, Option<UsbIdentity>) {
        (name.to_string(), identity)
    }

    #[test]
    fn non_usb_port_is_reopened_by_name() {
        assert_eq!(find_reconnect_port("/dev/ttyS0", None, &[]), Some("/dev/ttyS0".to_string()));
    }

    #[test]
    fn device_with_serial_number_is_found_under_another_name() {
        let identity = usb(0x303a, 0x1001, Some("D0:CF"));
        let available = [port("/dev/ttyUSB0", usb(0x0403, 0x6001, Some("FTAL"))), port("/dev/ttyACM1", identity.clone())];
        assert_eq!(find_reconnect_port("/dev/ttyACM0", identity.as_ref(), &available), Some("/dev/ttyACM1".to_string()));
    }

    #[test]
    fn same_name_is_preferred() {
        let identity = usb(0x303a, 0x1001, None);
        let available = [port("/dev/ttyACM1", identity.clone()), port("/dev/ttyACM0", identity.clone())];
        assert_eq!(find_reconnect_port("/dev/ttyACM0", identity.as_ref(), &available), Some("/dev/ttyACM0".to_string()));
    }

    #[test]
    fn device_not_back_yet_is_not_found() {
        let identity = usb(0x303a, 0x1001, Some("D0:CF"));
        let available = [port("/dev/ttyACM0", usb(0x303a, 0x1001, Some("OTHER")))];
        assert_eq!(find_reconnect_port("/dev/ttyACM0", identity.as_ref(), &available), None);
    }

    #[test]
    fn without_serial_number_a_single_candidate_is_accepted() {
        let identity = usb(0x0403, 0x6001, None);
        let available = [port("/dev/ttyUSB1", identity.clone())];
        assert_eq!(find_reconnect_port("/dev/ttyUSB0", identity.as_ref(), &available), Some("/dev/ttyUSB1".to_string()));
    }

    #[test]
    fn without_serial_number_several_candidates_are_ambiguous() {
        let identity = usb(0x0403, 0x6001, None);
        let available = [port("/dev/ttyUSB1", identity.clone()), port("/dev/ttyUSB2", identity.clone())];
        assert_eq!(find_reconnect_port("/dev/ttyUSB0", identity.as_ref(), &available), None);
    }
}

#[cfg(test)]
mod process_line_tests {
    use super::*;

    const R: &str = "R";
    const G: &str = "G";

    /// Plain-text, case-sensitive highlight rule, as the frontend sends it.
    fn rule(text: &str, color: &str) -> HighlightMessage {
        HighlightMessage {
            text: text.to_string(),
            color: color.to_string(),
            is_regex: false,
            case_sensitive: true,
            select_mode: HighlightSelectMode::Match,
            advanced_selections: Vec::new(),
            focus: false,
            remove: false,
        }
    }

    fn regex(text: &str, color: &str) -> HighlightMessage {
        HighlightMessage { is_regex: true, ..rule(text, color) }
    }

    fn whole_line(text: &str, color: &str) -> HighlightMessage {
        HighlightMessage { select_mode: HighlightSelectMode::WholeLine, ..rule(text, color) }
    }

    fn remove(rule: HighlightMessage) -> HighlightMessage {
        HighlightMessage { remove: true, ..rule }
    }

    /// Regex rule in advanced mode, with `(color, groups)` selections.
    fn advanced(text: &str, color: &str, selections: &[(&str, &str)]) -> HighlightMessage {
        HighlightMessage {
            select_mode: HighlightSelectMode::Custom,
            advanced_selections: selections
                .iter()
                .map(|(color, groups)| AdvancedSelectionMessage {
                    color: color.to_string(),
                    custom_select: groups.to_string(),
                })
                .collect(),
            ..regex(text, color)
        }
    }

    fn process(line: &str, rules: Vec<HighlightMessage>) -> Payload {
        let settings: Vec<HighlightSettings> =
            rules.into_iter().filter_map(build_highlight_settings).collect();
        process_line(line.to_string(), &settings, 1, None)
    }

    /// Renders the HTML message as the user sees it: text with `{COLOR:...}` around colored
    /// runs. Nested spans resolve to the innermost color, like in the browser.
    fn rendered(html: &str) -> String {
        let mut stack: Vec<String> = Vec::new();
        let mut chars: Vec<(char, Option<String>)> = Vec::new();
        let mut rest = html;
        while let Some(c) = rest.chars().next() {
            if let Some(after) = rest.strip_prefix("<span style=\"color:") {
                let end = after.find("\">").expect("unterminated span tag");
                let color = html_unescape(after[..end].trim_end_matches(';'));
                stack.push(color);
                rest = &after[end + 2..];
            } else if let Some(after) = rest.strip_prefix("</span>") {
                stack.pop().expect("unbalanced span");
                rest = after;
            } else if c == '<' {
                panic!("unexpected markup in {:?}", html);
            } else if c == '&' {
                let end = rest.find(';').expect("unterminated entity");
                let decoded = html_unescape(&rest[..=end]);
                chars.extend(decoded.chars().map(|d| (d, stack.last().cloned())));
                rest = &rest[end + 1..];
            } else {
                chars.push((c, stack.last().cloned()));
                rest = &rest[c.len_utf8()..];
            }
        }
        assert!(stack.is_empty(), "unbalanced span in {:?}", html);

        let mut out = String::new();
        let mut current: Option<String> = None;
        for (c, color) in chars {
            if color != current {
                if current.is_some() {
                    out.push('}');
                }
                if let Some(color) = &color {
                    out.push_str(&format!("{{{}:", color));
                }
                current = color;
            }
            out.push(c);
        }
        if current.is_some() {
            out.push('}');
        }
        out
    }

    fn html_unescape(text: &str) -> String {
        text.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&amp;", "&")
    }

    #[test]
    fn line_without_match_is_unchanged() {
        let payload = process("abc", vec![rule("x", R)]);
        assert_eq!(payload.message, "abc");
        assert_eq!(payload.rawline, None);
        assert!(!payload.matched);
    }

    #[test]
    fn plain_text_highlights_every_occurrence() {
        let payload = process("err x err", vec![rule("err", R)]);
        assert_eq!(rendered(&payload.message), "{R:err} x {R:err}");
        assert_eq!(payload.rawline.as_deref(), Some("err x err"));
    }

    #[test]
    fn plain_text_case_insensitive_keeps_original_casing() {
        let rule = HighlightMessage { case_sensitive: false, ..rule("err", R) };
        assert_eq!(rendered(&process("Err x ERR", vec![rule]).message), "{R:Err} x {R:ERR}");
    }

    #[test]
    fn regex_highlights_every_match() {
        assert_eq!(rendered(&process("a1 b22", vec![regex(r"\d+", R)]).message), "a{R:1} b{R:22}");
    }

    #[test]
    fn regex_case_insensitive() {
        let rule = HighlightMessage { case_sensitive: false, ..regex("ERR", R) };
        assert_eq!(rendered(&process("err", vec![rule]).message), "{R:err}");
    }

    #[test]
    fn whole_line_colors_the_whole_line() {
        assert_eq!(rendered(&process("abc", vec![whole_line("b", R)]).message), "{R:abc}");
    }

    #[test]
    fn whole_line_rule_follows_rule_order_priority() {
        assert_eq!(rendered(&process("abc", vec![whole_line("a", R), rule("b", G)]).message), "{R:a}{G:b}{R:c}");
        assert_eq!(rendered(&process("abc", vec![rule("b", G), whole_line("a", R)]).message), "{R:abc}");
    }

    #[test]
    fn last_whole_line_rule_wins() {
        assert_eq!(rendered(&process("abc", vec![whole_line("a", R), whole_line("b", G)]).message), "{G:abc}");
    }

    #[test]
    fn later_rule_wins_on_overlap() {
        assert_eq!(rendered(&process("error", vec![rule("error", R), rule("err", G)]).message), "{G:err}{R:or}");
    }

    #[test]
    fn remove_plain_text() {
        let payload = process("a--b", vec![remove(rule("--", R))]);
        assert_eq!(payload.message, "ab");
        assert_eq!(payload.rawline.as_deref(), Some("a--b"));
        assert!(!payload.removed_line);
    }

    #[test]
    fn later_rules_see_the_text_left_by_remove() {
        assert_eq!(rendered(&process("a-b", vec![remove(rule("-", R)), rule("ab", G)]).message), "{G:ab}");
    }

    #[test]
    fn remove_regex() {
        assert_eq!(process("abc   ", vec![remove(regex(r"\s+$", R))]).message, "abc");
    }

    #[test]
    fn remove_whole_line_stops_processing() {
        let payload = process("abc", vec![remove(whole_line("b", R)), HighlightMessage { focus: true, ..rule("a", G) }]);
        assert_eq!(payload.message, "");
        assert!(payload.removed_line);
        assert!(!payload.matched);
        assert_eq!(payload.rawline.as_deref(), Some("abc"));
    }

    #[test]
    fn advanced_colors_each_group() {
        let rule = advanced(r"(\w+)=(\d+)", R, &[(R, "1"), (G, "2")]);
        assert_eq!(rendered(&process("x=1 y=22", vec![rule]).message), "{R:x}={G:1} {R:y}={G:22}");
    }

    #[test]
    fn rules_sent_by_the_highlight_tab_are_accepted() {
        // As `toHighlightPayload` sends a whole line rule and an advanced one
        let rules: Vec<HighlightMessage> = serde_json::from_str(r##"[
            {"text":"err","color":"#ff0000","is_regex":false,"case_sensitive":true,"select_mode":"whole_line","focus":true,"remove":false},
            {"text":"(\\w+)=(\\d+)","color":"#00ff00","is_regex":true,"case_sensitive":true,"select_mode":"custom","focus":false,"remove":false,
             "advanced_selections":[{"color":"#0000ff","custom_select":"2"}]}
        ]"##).unwrap();
        let payload = process("err x=1", rules);
        assert_eq!(rendered(&payload.message), "{#ff0000:err x=}{#0000ff:1}");
        assert!(payload.matched);
    }

    #[test]
    fn rule_without_text_is_skipped() {
        // A new row of the Highlight tab, not filled yet
        let payload = process("abc", vec![rule("", R), HighlightMessage { focus: true, ..regex("", G) }]);
        assert_eq!((payload.message.as_str(), payload.rawline, payload.matched), ("abc", None, false));
    }

    #[test]
    fn advanced_on_plain_text_colors_the_matches() {
        let rule = HighlightMessage { is_regex: false, ..advanced("(a)", G, &[(R, "1")]) };
        assert_eq!(rendered(&process("x(a)", vec![rule]).message), "x{G:(a)}");
    }

    #[test]
    fn advanced_overlapping_groups_earliest_then_shortest_wins() {
        // Groups are sorted by (start, end); a group overlapping an already kept one is skipped
        let rule = advanced(r"((a)b)", R, &[(G, "1"), (R, "2")]);
        assert_eq!(rendered(&process("ab", vec![rule]).message), "{R:a}b");
    }

    #[test]
    fn advanced_without_groups_colors_the_whole_match() {
        let rule = advanced(r"\d+", G, &[(R, "")]);
        assert_eq!(rendered(&process("a12", vec![rule]).message), "a{G:12}");
    }

    #[test]
    fn remove_advanced_removes_selected_groups() {
        let rule = remove(advanced(r"(\d+)-(\d+)", R, &[(R, "1")]));
        assert_eq!(process("a 12-34 b", vec![rule]).message, "a -34 b");
    }

    #[test]
    fn focus_is_set_by_highlight_rules_only() {
        assert!(process("abc", vec![HighlightMessage { focus: true, ..rule("b", R) }]).matched);
        assert!(!process("abc", vec![remove(HighlightMessage { focus: true, ..rule("b", R) })]).matched);
    }

    #[test]
    fn html_characters_in_the_log_are_escaped() {
        let payload = process("if a <b && c> d", vec![]);
        assert_eq!(payload.message, "if a &lt;b &amp;&amp; c&gt; d");
        // Refresh, Save and the MCP store read `rawline` when present, `message` otherwise
        assert_eq!(payload.rawline.as_deref(), Some("if a <b && c> d"));
    }

    #[test]
    fn line_breaks_in_the_log_are_shown_as_spaces() {
        let payload = process("a\rb\nc", vec![rule("b", R)]);
        assert_eq!(payload.message, "a <span style=\"color:R;\">b</span> c");
        assert_eq!(payload.rawline.as_deref(), Some("a\rb\nc"));
    }

    #[test]
    fn html_in_the_log_is_never_interpreted() {
        let payload = process("<img src=x onerror=alert(1)>", vec![rule("img", R)]);
        assert_eq!(
            payload.message,
            "&lt;<span style=\"color:R;\">img</span> src=x onerror=alert(1)&gt;"
        );
        assert_eq!(rendered(&payload.message), "<{R:img} src=x onerror=alert(1)>");
    }

    #[test]
    fn rules_can_match_html_characters() {
        assert_eq!(rendered(&process("a <tag> b", vec![rule("<tag>", R)]).message), "a {R:<tag>} b");
        assert_eq!(rendered(&process("x & y", vec![regex("&", R)]).message), "x {R:&} y");
    }

    #[test]
    fn rules_do_not_match_entities_or_markup() {
        let rules = vec![rule("e", "#cc7f12"), rule("lt", G), rule("span", G), regex(r"\d", G)];
        assert_eq!(rendered(&process("e <", rules).message), "{#cc7f12:e} <");
    }

    #[test]
    fn anchored_regex_matches_after_whole_line_rule() {
        assert_eq!(rendered(&process("ab", vec![whole_line("a", R), regex("^a", G)]).message), "{G:a}{R:b}");
    }

    #[test]
    fn match_can_span_text_colored_by_an_earlier_rule() {
        assert_eq!(rendered(&process("error x", vec![rule("rr", R), rule("error x", G)]).message), "{G:error x}");
    }

    #[test]
    fn color_value_is_escaped() {
        let payload = process("a", vec![rule("a", "red\" onmouseover=\"x")]);
        assert_eq!(payload.message, "<span style=\"color:red&quot; onmouseover=&quot;x;\">a</span>");
    }

    #[test]
    fn reprocessing_rawline_gives_the_same_message() {
        let rules = || vec![rule("b", R), remove(rule("-", G))];
        let first = process("a <b> - &", rules());
        let second = process(first.rawline.as_deref().unwrap(), rules());
        assert_eq!(first.message, second.message);
    }

    #[test]
    fn plain_text_rule_is_not_a_regex() {
        assert_eq!(rendered(&process("a.b axb", vec![rule("a.b", R)]).message), "{R:a.b} axb");
    }

    #[test]
    fn multibyte_characters_are_kept_intact() {
        let payload = process("été ° ok", vec![rule("t", R), remove(rule("°", G))]);
        assert_eq!(rendered(&payload.message), "é{R:t}é  ok");
    }

    #[test]
    fn marker_is_escaped_and_listed_in_focus() {
        let payload = marker_payload("<MARK>".to_string(), 3, Some(7));
        assert_eq!(payload.message, "&lt;MARK&gt;");
        assert_eq!(payload.rawline.as_deref(), Some("<MARK>"));
        assert!(payload.marker && payload.matched && !payload.removed_line);
        assert_eq!((payload.id, payload.timestamp), (3, Some(7)));
    }

    #[test]
    fn sent_line_is_escaped_and_listed_in_focus() {
        let payload = sent_payload(">> <AT>".to_string(), 3, Some(7));
        assert_eq!(payload.message, "&gt;&gt; &lt;AT&gt;");
        assert_eq!(payload.rawline.as_deref(), Some(">> <AT>"));
        assert!(payload.sent && payload.matched && !payload.marker && !payload.removed_line);
        assert_eq!((payload.id, payload.timestamp), (3, Some(7)));
    }

    #[test]
    fn line_endings_are_the_expected_bytes() {
        let ending = |name: &str| serde_json::from_str::<LineEnding>(&format!("\"{name}\"")).unwrap().bytes();
        assert_eq!(ending("none"), b"");
        assert_eq!(ending("lf"), b"\n");
        assert_eq!(ending("cr"), b"\r");
        assert_eq!(ending("crlf"), b"\r\n");
    }

    #[test]
    fn timestamp_is_passed_through() {
        let settings: Vec<HighlightSettings> = Vec::new();
        assert_eq!(process_line("a".to_string(), &settings, 1, Some(42)).timestamp, Some(42));
        assert_eq!(process_line("a".to_string(), &settings, 1, None).timestamp, None);
    }

    #[test]
    fn empty_regex_match_counts_as_match_without_color() {
        let payload = process("abc", vec![regex("x*", R)]);
        assert_eq!(rendered(&payload.message), "abc");
        assert_eq!(payload.rawline.as_deref(), Some("abc"));
    }
}

/// Application with the state of KazeSerial on the mock runtime, for the tests of the commands.
#[cfg(test)]
mod test_app {
    use super::*;
    use tauri::Listener;

    /// Ids of the main log list, updated from the events as `page.tsx` does.
    pub type Window = Arc<std::sync::Mutex<Vec<u64>>>;

    fn ids_of(payload: &str) -> Vec<u64> {
        let lines: Vec<serde_json::Value> = serde_json::from_str(payload).unwrap();
        lines.iter().map(|line| line["id"].as_u64().unwrap()).collect()
    }

    pub fn app_with_window() -> (tauri::App<tauri::test::MockRuntime>, Window) {
        let app = tauri::test::mock_app();
        app.manage(AppState::new());
        // Tests never write log files
        app.state::<AppState>()
            .log_files
            .lock()
            .unwrap()
            .set_settings(log_file::LogFileSettings { enabled: false, ..Default::default() });
        let window: Window = Default::default();
        let list = window.clone();
        app.listen_any("serial-data", move |event| {
            let line: serde_json::Value = serde_json::from_str(event.payload()).unwrap();
            list.lock().unwrap().push(line["id"].as_u64().unwrap());
        });
        let list = window.clone();
        app.listen_any("serial-datas-append", move |event| list.lock().unwrap().extend(ids_of(event.payload())));
        let list = window.clone();
        app.listen_any("serial-datas", move |event| *list.lock().unwrap() = ids_of(event.payload()));
        (app, window)
    }
}

#[cfg(test)]
mod refresh_tests {
    use super::*;
    use test_app::app_with_window;

    #[test]
    fn lines_received_during_a_refresh_are_kept_once() {
        let (app, window) = app_with_window();
        let handle = app.handle().clone();
        tauri::async_runtime::block_on(async move {
            let lines = (0..20_000).map(|i| format!("line {i}")).collect();
            publish_append(&handle, process_batch(&handle, with_timestamp(lines, Some(1))).await).await;

            // Lines received from the serial port while the log is refreshed again and again
            let serial = handle.clone();
            let receiving = tokio::spawn(async move {
                let state = serial.state::<AppState>();
                for i in 0..2_000 {
                    let id = state.message_id_counter.fetch_add(1, Ordering::SeqCst);
                    publish_one(&serial, process_line(format!("serial {i}"), &[], id, Some(now_ms()))).await;
                    tokio::task::yield_now().await;
                }
            });
            while !receiving.is_finished() {
                refresh(&handle).await;
            }
            receiving.await.unwrap();

            // Counts rather than the lists, which would be unreadable on failure
            let lost = |ids: &[u64]| {
                let ids: HashSet<&u64> = ids.iter().collect();
                (1..=22_000).filter(|id| !ids.contains(id)).count()
            };
            let stored = handle.state::<AppState>().log_store.map_records(|record| record.id).await;
            assert_eq!((lost(&stored), stored.len()), (0, 22_000), "lines lost, lines recorded");
            assert!(stored.windows(2).all(|pair| pair[0] < pair[1]), "lines recorded in order");
            let shown = window.lock().unwrap().clone();
            assert_eq!((lost(&shown), shown.len()), (0, 22_000), "lines lost, lines shown");
            assert!(shown == stored, "the window shows the recorded lines");
        });
    }

    #[test]
    fn refresh_keeps_ids_timestamps_and_markers() {
        let (app, window) = app_with_window();
        let handle = app.handle().clone();
        tauri::async_runtime::block_on(async move {
            let state = handle.state::<AppState>();
            publish_append(&handle, process_batch(&handle, with_timestamp(vec!["a".into(), "b".into()], Some(7))).await).await;
            publish_one(&handle, state.next_marker(Some(8))).await;
            *state.highlights.lock().await = Arc::new(vec![build_highlight_settings(HighlightMessage {
                text: "b".into(),
                color: "R".into(),
                is_regex: false,
                case_sensitive: true,
                select_mode: HighlightSelectMode::Match,
                advanced_selections: Vec::new(),
                focus: true,
                remove: false,
            })
            .unwrap()]);

            refresh(&handle).await;

            let records = state.log_store.map_records(LogRecord::clone).await;
            let summary: Vec<_> = records.iter().map(|r| (r.id, r.text.as_str(), r.timestamp, r.marker, r.focus)).collect();
            assert_eq!(summary, vec![
                (1, "a", Some(7), false, false),
                (2, "b", Some(7), false, true),
                (3, "----- MARK 1 -----", Some(8), true, true),
            ]);
            assert_eq!(*window.lock().unwrap(), vec![1, 2, 3]);
        });
    }

    #[test]
    fn refresh_keeps_sent_lines_out_of_the_rules() {
        let (app, _window) = app_with_window();
        let handle = app.handle().clone();
        tauri::async_runtime::block_on(async move {
            let state = handle.state::<AppState>();
            publish_one(&handle, sent_payload(">> AT".into(), 1, Some(7))).await;
            *state.highlights.lock().await = Arc::new(vec![build_highlight_settings(HighlightMessage {
                text: "AT".into(),
                color: "R".into(),
                is_regex: false,
                case_sensitive: true,
                select_mode: HighlightSelectMode::Match,
                advanced_selections: Vec::new(),
                focus: false,
                remove: true,
            })
            .unwrap()]);

            refresh(&handle).await;

            let records = state.log_store.map_records(LogRecord::clone).await;
            let summary: Vec<_> = records.iter().map(|r| (r.text.as_str(), r.sent, r.focus, r.removed)).collect();
            assert_eq!(summary, vec![(">> AT", true, true, false)]);
        });
    }
}

#[cfg(test)]
mod send_tests {
    use super::*;
    use test_app::app_with_window;

    #[test]
    fn sending_without_open_port_fails_and_logs_nothing() {
        let (app, window) = app_with_window();
        let handle = app.handle().clone();
        tauri::async_runtime::block_on(async move {
            let state = handle.state::<AppState>();
            let result = write_serial(&handle, &state, "AT".into(), LineEnding::Lf).await;
            assert_eq!(result, Err("not connected".to_string()));
            assert_eq!(state.log_store.map_records(|record| record.id).await, Vec::<u64>::new());
            assert!(window.lock().unwrap().is_empty());
        });
    }

    #[cfg(unix)]
    #[test]
    fn sent_text_is_written_with_its_line_ending_and_logged() {
        use std::io::Read;
        let (app, window) = app_with_window();
        let handle = app.handle().clone();
        let (mut device, port) = serialport::TTYPort::pair().unwrap();
        device.set_timeout(std::time::Duration::from_secs(1)).unwrap();
        tauri::async_runtime::block_on(async move {
            let state = handle.state::<AppState>();
            let port: Box<dyn SerialPort> = Box::new(port);
            set_serial_open(&handle, true, writer_of(port.as_ref())).await;

            write_serial(&handle, &state, "AT+RST".into(), LineEnding::Crlf).await.unwrap();

            let mut received = [0u8; 8];
            device.read_exact(&mut received).unwrap();
            assert_eq!(&received, b"AT+RST\r\n");
            let records = state.log_store.map_records(LogRecord::clone).await;
            let summary: Vec<_> = records.iter().map(|r| (r.text.as_str(), r.sent, r.focus)).collect();
            assert_eq!(summary, vec![(">> AT+RST", true, true)]);
            assert_eq!(window.lock().unwrap().len(), 1);
            drop(port);
        });
    }
}

#[cfg(test)]
mod system_message_tests {
    use super::*;
    use chrono::TimeZone;
    use tauri::Listener;

    #[test]
    fn system_message_shows_its_timestamp_in_local_time() {
        let app = tauri::test::mock_app();
        app.manage(AppState::new());
        let received = Arc::new(std::sync::Mutex::new(None));
        let slot = received.clone();
        app.listen_any("serial-data", move |event| {
            *slot.lock().unwrap() = Some(serde_json::from_str::<serde_json::Value>(event.payload()).unwrap());
        });

        tauri::async_runtime::block_on(emit_system_msg(app.handle(), "hello".to_string()));

        let payload = received.lock().unwrap().take().expect("a serial-data event");
        let timestamp = payload["timestamp"].as_i64().unwrap();
        let local = chrono::Local.timestamp_millis_opt(timestamp).unwrap();
        assert_eq!(payload["message"], local.format("[%H:%M:%S] KazeSerial: hello").to_string());
    }
}

#[cfg(test)]
mod file_watch_tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::AtomicUsize;
    use tauri::Listener;
    use test_app::app_with_window;

    fn texts(app: &AppHandle<impl Runtime>) -> Vec<String> {
        tauri::async_runtime::block_on(app.state::<AppState>().log_store.map_records(|r| r.text.clone()))
    }

    #[test]
    fn following_again_replaces_the_previous_watcher() {
        let (app, window) = app_with_window();
        let handle = app.handle().clone();
        let stopped = Arc::new(AtomicUsize::new(0));
        let count = stopped.clone();
        app.listen_any("file-watch-stopped", move |_| { count.fetch_add(1, Ordering::SeqCst); });
        let path = std::env::temp_dir().join(format!("kazeserial_follow_{}.log", std::process::id()));
        std::fs::write(&path, "a\n").unwrap();
        let name = path.to_string_lossy().to_string();

        tauri::async_runtime::block_on(async {
            follow_file(&handle, name.clone()).await.unwrap();
            follow_file(&handle, name.clone()).await.unwrap();
            std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"b\n").unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        });

        assert_eq!(texts(&handle), vec!["a", "b"], "the new line is followed once");
        assert_eq!(window.lock().unwrap().len(), 2);
        assert_eq!(stopped.load(Ordering::SeqCst), 0, "the replaced watcher does not report a stop");
        assert!(handle.state::<AppState>().file_watch_active.load(Ordering::SeqCst));

        // Stop: reported once, and nothing is followed anymore
        tauri::async_runtime::block_on(async {
            stop_file_watch(handle.state::<AppState>()).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"c\n").unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        });
        assert_eq!(stopped.load(Ordering::SeqCst), 1);
        assert_eq!(texts(&handle), vec!["a", "b"]);
        assert!(!handle.state::<AppState>().file_watch_active.load(Ordering::SeqCst));
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(all(test, unix))]
mod serial_tests {
    use super::*;
    use std::io::Write;
    use std::time::{Duration, Instant};
    use test_app::app_with_window;

    /// Pseudo-terminal standing for a device: bytes written to the master side are received by
    /// the port opened under `name`.
    fn device() -> (serialport::TTYPort, serialport::TTYPort, String) {
        let (mut master, slave) = serialport::TTYPort::pair().expect("a pseudo-terminal");
        master.set_timeout(Duration::from_secs(10)).unwrap();
        let name = slave.name().expect("the pseudo-terminal name");
        (master, slave, name)
    }

    fn texts(app: &AppHandle<impl Runtime>) -> Vec<String> {
        tauri::async_runtime::block_on(app.state::<AppState>().log_store.map_records(|r| r.text.clone()))
    }

    fn wait_for_records(app: &AppHandle<impl Runtime>, count: usize, timeout: Duration) {
        let start = Instant::now();
        while texts(app).len() < count && start.elapsed() < timeout {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn disconnect(app: &AppHandle<impl Runtime>) {
        let state = app.state::<AppState>();
        state.serial_session.fetch_add(1, Ordering::SeqCst);
        tauri::async_runtime::block_on(async { *state.serial_connection.lock().await = None });
    }

    #[test]
    fn lines_and_non_ascii_bytes_are_published() {
        let (app, window) = app_with_window();
        let handle = app.handle().clone();
        let (mut master, _slave, name) = device();
        tauri::async_runtime::block_on(connect(&handle, name, None, 115_200, false)).unwrap();

        master.write_all(b"first\r\nsecond\xe9\nthi").unwrap();
        master.write_all(b"rd\r\n").unwrap();
        wait_for_records(&handle, 5, Duration::from_secs(5));

        let received = texts(&handle);
        assert!(received[0].ends_with("established"), "{:?}", received[0]);
        assert_eq!(received[1..], ["first", "0xe9 ", "second", "third"]);
        assert_eq!(window.lock().unwrap().len(), 5);

        // Disconnect: the read loop releases the port within its read timeout
        disconnect(&handle);
        std::thread::sleep(SERIAL_READ_TIMEOUT * 2);
        master.write_all(b"after\n").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(texts(&handle).len(), 5);
    }

    /// Lines per second received from the serial port, run with
    /// `cargo test --release serial_throughput -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn serial_throughput() {
        let (app, _window) = app_with_window();
        let handle = app.handle().clone();
        let (mut master, _slave, name) = device();
        tauri::async_runtime::block_on(connect(&handle, name, None, 921_600, false)).unwrap();
        let lines = 20_000;
        let writer = std::thread::spawn(move || {
            for i in 0..lines {
                master.write_all(format!("[{i:08}] INFO: received packet len=42 flags=0x1f ok\r\n").as_bytes()).unwrap();
            }
            master
        });
        let start = Instant::now();
        wait_for_records(&handle, lines + 1, Duration::from_secs(120));
        let elapsed = start.elapsed();
        let _master = writer.join().unwrap();
        assert_eq!(texts(&handle).len(), lines + 1);
        println!("{} lines in {:.2} s: {:.0} lines/s", lines, elapsed.as_secs_f64(), lines as f64 / elapsed.as_secs_f64());
        disconnect(&handle);
    }
}
