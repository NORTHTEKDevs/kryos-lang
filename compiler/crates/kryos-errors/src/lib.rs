//! Kryos diagnostic engine - errors, warnings, source spans.

pub mod codes;
pub mod explain;
pub mod stage;

/// Panic payload used by a compiler pass to abort on a bounded resource
/// limit (e.g. generic monomorphization depth/count/type-size -- see
/// `kryos-types`'s `InferenceEngine::resolve` and `kryos-mir`'s
/// `monomorphize`/`mono_mangled_name`, LEDGER items 19/23) instead of
/// letting the process exhaust memory or hang unresponsive with no
/// diagnostic. A caller that can safely recover (return an ordinary
/// `Diagnostic` instead of propagating the panic) should use
/// `ResourceLimitExceeded::catch`, which converts exactly this payload type
/// into a normal `Err` and re-raises any OTHER panic unchanged.
#[derive(Debug, Clone)]
pub struct ResourceLimitExceeded {
    pub message: String,
}

thread_local! {
    /// When true, this thread's installed panic hook swallows the default
    /// "thread '...' panicked at ..." trace for a panic in flight. Set only
    /// for the duration of `ResourceLimitExceeded::catch`'s inner call, and
    /// only ever consulted on the panicking thread itself (see `catch`'s
    /// doc comment for why this can't affect any other thread).
    static SUPPRESS_PANIC_HOOK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

static INSTALL_HOOK: std::sync::Once = std::sync::Once::new();

impl ResourceLimitExceeded {
    /// Panic with this payload, aborting the enclosing compiler pass.
    pub fn abort(message: String) -> ! {
        std::panic::panic_any(ResourceLimitExceeded { message })
    }

    /// Run `f`, catching a panic raised via `abort` and returning it as an
    /// `Err` instead of letting it propagate. The default panic hook's raw
    /// "thread '...' panicked at ..." trace is suppressed for exactly this
    /// intentional, bounded abort, so a caller sees only the clean
    /// diagnostic it builds from the returned message -- not a trace that
    /// reads like an internal-compiler-error crash. Any OTHER panic is
    /// re-raised via `resume_unwind` with its normal hook output intact;
    /// only a panic actually raised by `abort` can ever be suppressed.
    ///
    /// Suppression is THREAD-LOCAL, not a global hook swap: the shared hook
    /// installed once via `INSTALL_HOOK` consults a per-thread flag, so a
    /// genuine, unrelated panic firing concurrently on another thread while
    /// this call is in flight still prints normally. Reentrant (nested)
    /// calls on the same thread save/restore the flag correctly.
    pub fn catch<F, T>(f: F) -> Result<T, ResourceLimitExceeded>
    where
        F: FnOnce() -> T + std::panic::UnwindSafe,
    {
        INSTALL_HOOK.call_once(|| {
            let default_hook = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                let suppress = SUPPRESS_PANIC_HOOK.with(|c| c.get());
                if !suppress {
                    default_hook(info);
                }
            }));
        });
        let prev = SUPPRESS_PANIC_HOOK.with(|c| c.replace(true));
        let result = std::panic::catch_unwind(f);
        SUPPRESS_PANIC_HOOK.with(|c| c.set(prev));
        match result {
            Ok(v) => Ok(v),
            Err(payload) => match payload.downcast::<ResourceLimitExceeded>() {
                Ok(limit) => Err(*limit),
                Err(other) => std::panic::resume_unwind(other),
            },
        }
    }
}

/// Source location span: file_id, start byte offset, end byte offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Span {
    pub file_id: u32,
    pub start: u32,
    pub end: u32,
}

impl Span {
    pub const DUMMY: Span = Span {
        file_id: 0,
        start: 0,
        end: 0,
    };

    pub fn new(file_id: u32, start: u32, end: u32) -> Self {
        Self {
            file_id,
            start,
            end,
        }
    }

    pub fn merge(self, other: Span) -> Span {
        debug_assert_eq!(self.file_id, other.file_id);
        Span {
            file_id: self.file_id,
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }
}

/// Severity level for diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Error,
    Warning,
    Info,
    Help,
}

/// A labeled span within a diagnostic.
#[derive(Debug, Clone)]
pub struct Label {
    pub span: Span,
    pub message: String,
    pub is_primary: bool,
}

/// A suggested change. With both `span` and `replacement` it is a mechanical
/// edit: replace the bytes of `span` with `replacement` (an empty span
/// inserts). Otherwise it is advice in `message` only.
#[derive(Debug, Clone, PartialEq)]
pub struct Fix {
    pub message: String,
    pub span: Option<Span>,
    pub replacement: Option<String>,
}

/// Machine-readable data a diagnostic may carry for `--message-format=json`.
#[derive(Debug, Clone, Default)]
pub struct DiagExtra {
    /// For a capability diagnostic: the set the enclosing function must
    /// declare for it to go away (its declared set plus `missing_caps`).
    pub caps: Vec<String>,
    /// For a capability diagnostic: the capabilities the site lacks.
    pub missing_caps: Vec<String>,
    pub fixes: Vec<Fix>,
}

/// Contract ghosts (`__kryos_contract_req_<f>_<i>`, v1.6 P2) are compiler
/// made: a diagnostic names the contract the user wrote instead, and the
/// loop-invariant marker reads as `@invariant`.
pub fn humanize_contract_names(s: String) -> String {
    const GHOST: &str = "__kryos_contract_";
    if !s.contains("__kryos_") {
        return s;
    }
    fn describe(ident: &str) -> Option<String> {
        let (kind, rest) = if let Some(r) = ident.strip_prefix("__kryos_contract_req_") {
            ("requires", r)
        } else {
            ("ensures", ident.strip_prefix("__kryos_contract_ens_")?)
        };
        let (f, idx) = rest.rsplit_once('_')?;
        idx.parse::<usize>().ok()?;
        Some(format!("the `@{kind}` contract of `{f}`"))
    }
    let mut out = String::with_capacity(s.len());
    let mut rest: &str = &s;
    while let Some(i) = rest.find(GHOST) {
        let end = rest[i..]
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(rest.len(), |e| i + e);
        // A ghost name starts at an identifier boundary; a ghost-shaped
        // tail inside a longer name is printed as written.
        let inside_name = rest[..i].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let described = if inside_name { None } else { describe(&rest[i..end]) };
        let Some(text) = described else {
            out.push_str(&rest[..end]);
            rest = &rest[end..];
            continue;
        };
        let mut head = &rest[..i];
        let mut tail = end;
        if head.ends_with('`') && rest[end..].starts_with('`') {
            head = &head[..head.len() - 1];
            tail += 1;
            if let Some(h) = head.strip_suffix("function ") {
                head = h;
            }
        }
        out.push_str(head);
        out.push_str(&text);
        rest = &rest[tail..];
    }
    out.push_str(rest);
    out.replace("`__kryos_loop_inv`", "`@invariant`")
}

/// A single diagnostic (error, warning, etc.).
#[derive(Debug, Clone)]
pub struct Diagnostic {
    pub level: Level,
    pub message: String,
    pub labels: Vec<Label>,
    pub notes: Vec<String>,
    pub code: Option<String>,
    /// Boxed so a diagnostic stays small: functions return
    /// `Result<_, Diagnostic>` on hot paths.
    pub extra: Option<Box<DiagExtra>>,
}

impl Diagnostic {
    fn new(level: Level, message: String) -> Self {
        Self {
            level,
            message,
            labels: Vec::new(),
            notes: Vec::new(),
            code: None,
            extra: None,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self::new(Level::Error, humanize_contract_names(message.into()))
    }

    pub fn warning(message: impl Into<String>) -> Self {
        Self::new(Level::Warning, humanize_contract_names(message.into()))
    }

    pub fn extra_mut(&mut self) -> &mut DiagExtra {
        self.extra.get_or_insert_with(Default::default)
    }

    pub fn caps(&self) -> &[String] {
        self.extra.as_ref().map_or(&[], |e| &e.caps)
    }

    pub fn missing_caps(&self) -> &[String] {
        self.extra.as_ref().map_or(&[], |e| &e.missing_caps)
    }

    pub fn fixes(&self) -> &[Fix] {
        self.extra.as_ref().map_or(&[], |e| &e.fixes)
    }

    pub fn with_caps(mut self, inferred: Vec<String>, missing: Vec<String>) -> Self {
        let e = self.extra_mut();
        e.caps = inferred;
        e.missing_caps = missing;
        self
    }

    pub fn with_fix(mut self, fix: Fix) -> Self {
        self.extra_mut().fixes.push(fix);
        self
    }

    pub fn with_label(mut self, span: Span, message: impl Into<String>) -> Self {
        self.labels.push(Label {
            span,
            message: humanize_contract_names(message.into()),
            is_primary: self.labels.is_empty(),
        });
        self
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }

    pub fn is_error(&self) -> bool {
        self.level == Level::Error
    }
}

/// Source file registry - maps file IDs to names and contents.
#[derive(Debug, Default)]
pub struct SourceMap {
    files: Vec<SourceFile>,
    /// Files registered at a fixed id (imported modules: their ids are
    /// process-wide and baked into cached ASTs, so they cannot be renumbered).
    at_ids: std::collections::BTreeMap<u32, SourceFile>,
}

#[derive(Debug)]
pub struct SourceFile {
    pub name: String,
    pub source: String,
    line_starts: Vec<u32>,
}

impl SourceMap {
    fn source_file(name: String, source: String) -> SourceFile {
        let line_starts = std::iter::once(0)
            .chain(source.match_indices('\n').map(|(i, _)| (i + 1) as u32))
            .collect();
        SourceFile {
            name,
            source,
            line_starts,
        }
    }

    pub fn add_file(&mut self, name: String, source: String) -> u32 {
        let id = self.files.len() as u32;
        self.files.push(Self::source_file(name, source));
        id
    }

    /// Register a file at a fixed id outside the dense range (an imported
    /// module, whose id was assigned process-wide by the resolver).
    pub fn add_file_at(&mut self, id: u32, name: String, source: String) {
        debug_assert!(id as usize >= self.files.len(), "add_file_at over a dense id");
        self.at_ids.insert(id, Self::source_file(name, source));
    }

    pub fn get_file(&self, id: u32) -> Option<&SourceFile> {
        self.files.get(id as usize).or_else(|| self.at_ids.get(&id))
    }

    /// Convert a byte offset to (line, column), both 1-based.
    pub fn offset_to_line_col(&self, file_id: u32, offset: u32) -> (u32, u32) {
        let file = self.get_file(file_id).expect("offset_to_line_col: unknown file id");
        let line = file.line_starts.partition_point(|&s| s <= offset);
        let line_start = file.line_starts[line - 1];
        (line as u32, offset - line_start + 1)
    }

    /// Snapshot the per-file line-start offset tables, indexed by `file_id`.
    ///
    /// Used by debug-line instrumentation (the DAP debugger) to map a
    /// statement's byte-offset span to a 1-based source line at MIR lowering
    /// time without holding a borrow on the `SourceMap` itself.
    pub fn line_starts_snapshot(&self) -> Vec<Vec<u32>> {
        self.files.iter().map(|f| f.line_starts.clone()).collect()
    }

    /// Copy `other`'s fixed-id files ([`SourceMap::add_file_at`]) not yet here.
    pub fn merge_fixed(&mut self, other: &SourceMap) {
        for (id, f) in &other.at_ids {
            if self.get_file(*id).is_none() {
                self.add_file_at(*id, f.name.clone(), f.source.clone());
            }
        }
    }
}

impl Diagnostic {
    /// Point every span in file `from` at file `to` (merging per-file maps).
    pub fn renumber_file(&mut self, from: u32, to: u32) {
        let fix_spans = self
            .extra
            .iter_mut()
            .flat_map(|e| e.fixes.iter_mut())
            .filter_map(|f| f.span.as_mut());
        for span in self.labels.iter_mut().map(|l| &mut l.span).chain(fix_spans) {
            if span.file_id == from {
                span.file_id = to;
            }
        }
    }
}

/// ANSI escape codes for colored terminal output.
mod ansi {
    pub const RESET: &str = "\x1b[0m";
    pub const BOLD: &str = "\x1b[1m";
    pub const BOLD_RED: &str = "\x1b[1;31m";
    pub const BOLD_YELLOW: &str = "\x1b[1;33m";
    pub const BOLD_CYAN: &str = "\x1b[1;36m";
    pub const BOLD_BLUE: &str = "\x1b[1;34m";
}

/// Renders a diagnostic to a string with ANSI colored output.
///
/// Colors:
/// - Red for errors
/// - Yellow for warnings
/// - Cyan for notes/suggestions
/// - Blue for line numbers and arrows
/// - Bold for messages
pub fn render_diagnostic(diag: &Diagnostic, source_map: &SourceMap) -> String {
    render_diagnostic_impl(diag, source_map, true)
}

/// Renders a diagnostic to a plain string without ANSI colors.
pub fn render_diagnostic_plain(diag: &Diagnostic, source_map: &SourceMap) -> String {
    render_diagnostic_impl(diag, source_map, false)
}

/// Longest source line a diagnostic will print verbatim.
const MAX_RENDERED_LINE: usize = 200;

/// The slice of `line` to show for a span at byte column `col`, plus the
/// column the caret takes inside that slice.
///
/// A short line is returned as is. A long one becomes a window around the
/// span, marked with `...` on the side that was cut, so the rendered
/// diagnostic stays bounded however long the line is. Cut points are moved to
/// char boundaries, so a multi-byte character is never split.
fn window_line(line: &str, col: usize) -> (String, usize) {
    if line.len() <= MAX_RENDERED_LINE {
        return (line.to_string(), col.min(line.len()));
    }
    const HALF: usize = MAX_RENDERED_LINE / 2;
    let col = col.min(line.len());
    let mut from = col.saturating_sub(HALF);
    let mut to = (col + HALF).min(line.len());
    while from > 0 && !line.is_char_boundary(from) {
        from -= 1;
    }
    while to < line.len() && !line.is_char_boundary(to) {
        to += 1;
    }
    let head = if from > 0 { "..." } else { "" };
    let tail = if to < line.len() { "..." } else { "" };
    (
        format!("{head}{}{tail}", &line[from..to]),
        head.len() + (col - from),
    )
}

fn render_diagnostic_impl(diag: &Diagnostic, source_map: &SourceMap, color: bool) -> String {
    let (level_str, level_color) = match diag.level {
        Level::Error => ("error", ansi::BOLD_RED),
        Level::Warning => ("warning", ansi::BOLD_YELLOW),
        Level::Info => ("info", ansi::BOLD_CYAN),
        Level::Help => ("help", ansi::BOLD_CYAN),
    };

    let mut out = String::new();

    // Header line: "error[E001]: message" with colors
    if color {
        if let Some(ref code) = diag.code {
            out.push_str(&format!(
                "{level_color}{level_str}[{code}]{reset}: {bold}{msg}{reset}\n",
                reset = ansi::RESET,
                bold = ansi::BOLD,
                msg = diag.message,
            ));
        } else {
            out.push_str(&format!(
                "{level_color}{level_str}{reset}: {bold}{msg}{reset}\n",
                reset = ansi::RESET,
                bold = ansi::BOLD,
                msg = diag.message,
            ));
        }
    } else if let Some(ref code) = diag.code {
        out.push_str(&format!("{level_str}[{code}]: {}\n", diag.message));
    } else {
        out.push_str(&format!("{level_str}: {}\n", diag.message));
    }

    for label in &diag.labels {
        if let Some(file) = source_map.get_file(label.span.file_id) {
            let (line, col) = source_map.offset_to_line_col(label.span.file_id, label.span.start);
            let arrow = if label.is_primary { "-->" } else { "   " };

            if color {
                out.push_str(&format!(
                    " {blue}{arrow}{reset} {}:{line}:{col}\n",
                    file.name,
                    blue = ansi::BOLD_BLUE,
                    reset = ansi::RESET,
                ));
            } else {
                out.push_str(&format!(" {arrow} {}:{line}:{col}\n", file.name));
            }

            let line_idx = (line - 1) as usize;
            if line_idx < file.line_starts.len() {
                let start = file.line_starts[line_idx] as usize;
                let end = file
                    .line_starts
                    .get(line_idx + 1)
                    .map(|&s| s as usize)
                    .unwrap_or(file.source.len());
                let full_line = file.source[start..end].trim_end();
                // A diagnostic must not be proportional to the line it points
                // at. A one-line generated file (minified source, a
                // 3 MB interpolation-bomb line) rendered its whole line plus
                // a caret padded to the column, so ONE error printed hundreds
                // of megabytes: a resource-exhaustion path through the error
                // path itself. Show a window around the span instead.
                let col_start = (col - 1) as usize;
                let (src_line, caret_col) = window_line(full_line, col_start);
                let src_line = src_line.as_str();

                if color {
                    out.push_str(&format!(
                        "  {blue}{line}{reset} | {src_line}\n",
                        blue = ansi::BOLD_BLUE,
                        reset = ansi::RESET,
                    ));
                } else {
                    out.push_str(&format!("  {line} | {src_line}\n"));
                }

                let span_len = (label.span.end - label.span.start) as usize;
                let padding = " ".repeat(caret_col);
                // Clamp the caret run to the visible portion of THIS line. A
                // MULTI-LINE span (e.g. a whole `match { .. }` expression) has
                // a byte length far larger than the one displayed line, so an
                // unclamped `^`.repeat(span_len) drew carets running off the
                // end of the shown line -- breaking any editor/LSP that maps
                // the caret range back to columns. Single-line spans are
                // unaffected (their length already fits the line).
                let max_underline = src_line.len().saturating_sub(caret_col).max(1);
                let underline = "^".repeat(span_len.min(max_underline).max(1));
                let line_num_width = format!("{line}").len();
                let gutter = " ".repeat(line_num_width + 2);

                if color {
                    out.push_str(&format!(
                        "{gutter}| {padding}{color}{underline} {msg}{reset}\n",
                        color = level_color,
                        msg = label.message,
                        reset = ansi::RESET,
                    ));
                } else {
                    out.push_str(&format!(
                        "{gutter}| {padding}{underline} {}\n",
                        label.message
                    ));
                }
            }
        }
    }

    for note in &diag.notes {
        if color {
            out.push_str(&format!(
                "  = {cyan}note{reset}: {note}\n",
                cyan = ansi::BOLD_CYAN,
                reset = ansi::RESET,
            ));
        } else {
            out.push_str(&format!("  = note: {note}\n"));
        }
    }

    // A program function named like a builtin is renamed `__kry_shadow_<name>`
    // before checking (kryos-driver `isolate_builtin_shadows`); the program
    // calls it by its own name, so that is the name a diagnostic shows.
    out.replace(SHADOW_PREFIX, "")
}

/// Prefix of a program function renamed because it is named like a builtin.
pub const SHADOW_PREFIX: &str = "__kry_shadow_";

/// Version of the `--message-format=json` schema (docs/commands.md, "Machine-readable diagnostics").
pub const JSON_SCHEMA_VERSION: u32 = 1;

fn unshadow(s: &str) -> String {
    s.replace(SHADOW_PREFIX, "")
}

fn span_json(span: Span, sm: &SourceMap) -> serde_json::Value {
    let Some(file) = sm.get_file(span.file_id) else {
        return serde_json::Value::Null;
    };
    let len = file.source.len() as u32;
    if span.start > len || span.end > len || span.start > span.end {
        return serde_json::Value::Null;
    }
    let (line, column) = sm.offset_to_line_col(span.file_id, span.start);
    let (end_line, end_column) = sm.offset_to_line_col(span.file_id, span.end);
    serde_json::json!({
        "file": file.name,
        "line": line,
        "column": column,
        "end_line": end_line,
        "end_column": end_column,
        "byte_start": span.start,
        "byte_end": span.end,
    })
}

/// The replacement a `did you mean `X`?` note names, if any.
fn did_you_mean(note: &str) -> Option<&str> {
    let after = &note[note.find("did you mean `")? + "did you mean `".len()..];
    Some(&after[..after.find('`')?])
}

/// The source text a span covers, when it lies in a file of the map.
fn span_text(sm: &SourceMap, span: Span) -> Option<&str> {
    let file = sm.get_file(span.file_id)?;
    file.source.get(span.start as usize..span.end as usize)
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// The part of `span` that is the misspelled name a did-you-mean note
/// corrects: the last whole-identifier occurrence, inside the span's text, of
/// a backticked word of the message (other than the suggestion). A label
/// often covers more than the name (`p.nme`, `p.gret()`), and replacing all
/// of it would drop the receiver. `None` when the name is not in the span.
fn narrow_to_name(sm: &SourceMap, span: Span, message: &str, suggestion: &str) -> Option<Span> {
    let text = span_text(sm, span)?;
    let bytes = text.as_bytes();
    for word in message.split('`').skip(1).step_by(2) {
        if word == suggestion || word.is_empty() || !word.bytes().all(is_ident_byte) {
            continue;
        }
        let hit = text.rmatch_indices(word).map(|(i, _)| i).find(|&i| {
            let end = i + word.len();
            (i == 0 || !is_ident_byte(bytes[i - 1])) && (end == bytes.len() || !is_ident_byte(bytes[end]))
        });
        if let Some(i) = hit {
            let start = span.start + i as u32;
            return Some(Span::new(span.file_id, start, start + word.len() as u32));
        }
    }
    None
}

/// An `@capabilities(..)` insertion belongs before the declaration's
/// modifiers: declaration spans start at `fn` / `actor`, after `pub` and
/// `async`, and an annotation between a modifier and its keyword does not
/// parse.
fn before_modifiers(sm: &SourceMap, at: Span) -> Span {
    let Some(file) = sm.get_file(at.file_id) else {
        return at;
    };
    let bytes = file.source.as_bytes();
    let mut i = (at.start as usize).min(bytes.len());
    loop {
        let mut j = i;
        while j > 0 && (bytes[j - 1] == b' ' || bytes[j - 1] == b'\t') {
            j -= 1;
        }
        let mut w = j;
        while w > 0 && is_ident_byte(bytes[w - 1]) {
            w -= 1;
        }
        match &file.source[w..j] {
            "pub" | "async" if j > w => i = w,
            _ => break,
        }
    }
    Span::new(at.file_id, i as u32, i as u32)
}

/// One diagnostic as a `--message-format=json` object (one line when printed
/// with `to_string`).
pub fn diagnostic_json(diag: &Diagnostic, sm: &SourceMap) -> serde_json::Value {
    let level = match diag.level {
        Level::Error => "error",
        Level::Warning => "warning",
        Level::Info => "info",
        Level::Help => "help",
    };
    let rule = diag.code.as_deref().and_then(|c| {
        explain::list()
            .into_iter()
            .find(|(code, _)| *code == c)
            .map(|(_, title)| title)
    });
    let primary = diag
        .labels
        .iter()
        .find(|l| l.is_primary)
        .or(diag.labels.first())
        .map(|l| l.span);
    let labels: Vec<serde_json::Value> = diag
        .labels
        .iter()
        .map(|l| {
            serde_json::json!({
                "span": span_json(l.span, sm),
                "message": unshadow(&l.message),
                "primary": l.is_primary,
            })
        })
        .collect();
    let mut fixes: Vec<Fix> = diag.fixes().to_vec();
    for f in &mut fixes {
        let insertion = f.span.is_some_and(|s| s.start == s.end);
        if insertion && f.replacement.as_deref().is_some_and(|r| r.starts_with("@capabilities(")) {
            f.span = f.span.map(|s| before_modifiers(sm, s));
        }
    }
    for note in &diag.notes {
        if let Some(name) = did_you_mean(note) {
            if !fixes.iter().any(|f| f.replacement.as_deref() == Some(name)) {
                let span = primary.and_then(|p| narrow_to_name(sm, p, &diag.message, name));
                fixes.push(Fix {
                    message: format!("replace with `{name}`"),
                    span,
                    replacement: span.map(|_| name.to_string()),
                });
            }
        }
    }
    let fixes: Vec<serde_json::Value> = fixes
        .iter()
        .map(|f| {
            // An edit is only an edit where it can be located; otherwise the
            // fix is advice.
            let span = f.span.map_or(serde_json::Value::Null, |s| span_json(s, sm));
            let replacement = if span.is_null() { None } else { f.replacement.clone() };
            serde_json::json!({
                "message": unshadow(&f.message),
                "span": span,
                "replacement": replacement,
            })
        })
        .collect();
    serde_json::json!({
        "type": "diagnostic",
        "schema": JSON_SCHEMA_VERSION,
        "level": level,
        "code": diag.code,
        "message": unshadow(&diag.message),
        "rule": rule,
        "explain": diag.code.as_ref().filter(|_| rule.is_some()).map(|c| format!("kryos explain {c}")),
        "span": primary.map_or(serde_json::Value::Null, |s| span_json(s, sm)),
        "labels": labels,
        "notes": diag.notes.iter().map(|n| unshadow(n)).collect::<Vec<_>>(),
        "inferred_caps": diag.caps(),
        "missing_caps": diag.missing_caps(),
        "suggested_fixes": fixes,
    })
}

/// The last line of a `--message-format=json` stream.
pub fn summary_json(success: bool, errors: usize, warnings: usize, shown: usize) -> serde_json::Value {
    serde_json::json!({
        "type": "summary",
        "schema": JSON_SCHEMA_VERSION,
        "success": success,
        "errors": errors,
        "warnings": warnings,
        "shown": shown,
    })
}

/// Collects diagnostics during compilation.
#[derive(Debug, Default)]
pub struct DiagnosticBag {
    diagnostics: Vec<Diagnostic>,
}

impl DiagnosticBag {
    pub fn new() -> Self {
        Self {
            diagnostics: Vec::new(),
        }
    }

    pub fn emit(&mut self, diag: Diagnostic) {
        self.diagnostics.push(diag);
    }

    pub fn has_errors(&self) -> bool {
        self.diagnostics.iter().any(|d| d.is_error())
    }

    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    pub fn into_diagnostics(self) -> Vec<Diagnostic> {
        self.diagnostics
    }

    pub fn error_count(&self) -> usize {
        self.diagnostics.iter().filter(|d| d.is_error()).count()
    }
}

#[cfg(test)]
mod humanize_tests {
    use super::humanize_contract_names;

    #[test]
    fn ghost_name_reads_as_its_contract() {
        let s = humanize_contract_names("call to `__kryos_contract_req_f_0` fails".to_string());
        assert_eq!(s, "call to the `@requires` contract of `f` fails");
    }

    /// P2 security review A2: a ghost-shaped tail inside a longer name is
    /// not a ghost and must be printed as written.
    #[test]
    fn ghost_shape_inside_a_name_is_left_alone() {
        let msg = "call to `x__kryos_contract_req_evil_0` requires capabilities [process]".to_string();
        assert_eq!(humanize_contract_names(msg.clone()), msg);
    }
}

#[cfg(test)]
mod json_tests {
    use super::*;

    fn sm_with(src: &str) -> SourceMap {
        let mut sm = SourceMap::default();
        sm.add_file("t.kry".to_string(), src.to_string());
        sm
    }

    #[test]
    fn json_has_schema_fields() {
        let sm = sm_with("fn main() {\n    let n: i64 = \"oops\"\n}\n");
        let d = Diagnostic::error("type mismatch: expected `i64`, found `str`")
            .with_label(Span::new(0, 16, 35), "expected type `i64`")
            .with_code("E0100");
        let v = diagnostic_json(&d, &sm);
        assert_eq!(v["type"], "diagnostic");
        assert_eq!(v["schema"], 1);
        assert_eq!(v["level"], "error");
        assert_eq!(v["code"], "E0100");
        assert_eq!(v["rule"], "type mismatch");
        assert_eq!(v["explain"], "kryos explain E0100");
        assert_eq!(v["span"]["file"], "t.kry");
        assert_eq!(v["span"]["line"], 2);
        assert_eq!(v["span"]["column"], 5);
        assert_eq!(v["span"]["end_line"], 2);
        assert_eq!(v["span"]["end_column"], 24);
        assert_eq!(v["span"]["byte_start"], 16);
        assert_eq!(v["span"]["byte_end"], 35);
        assert_eq!(v["labels"][0]["primary"], true);
        assert_eq!(v["labels"][0]["message"], "expected type `i64`");
        assert_eq!(v["inferred_caps"], serde_json::json!([]));
        assert_eq!(v["missing_caps"], serde_json::json!([]));
        assert_eq!(v["suggested_fixes"], serde_json::json!([]));
    }

    #[test]
    fn json_span_null_for_unknown_file() {
        let sm = sm_with("x\n");
        let d = Diagnostic::error("boom").with_label(Span::new(7, 0, 1), "here");
        let v = diagnostic_json(&d, &sm);
        assert!(v["span"].is_null());
        assert!(v["labels"][0]["span"].is_null());
        assert!(v["code"].is_null());
        assert!(v["rule"].is_null());
    }

    #[test]
    fn json_escapes_quotes_and_newlines() {
        let sm = sm_with("x\n");
        let d = Diagnostic::error("bad \"q\" \\ é\nline2").with_note("n\t\"x\"");
        let text = diagnostic_json(&d, &sm).to_string();
        assert!(!text.contains('\n'));
        let back: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(back["message"], "bad \"q\" \\ é\nline2");
        assert_eq!(back["notes"][0], "n\t\"x\"");
    }

    #[test]
    fn json_did_you_mean_note_becomes_fix() {
        let sm = sm_with("fn main() {\n    println(to_strng(n))\n}\n");
        let d = Diagnostic::error("undefined variable `to_strng`")
            .with_label(Span::new(0, 24, 32), "here")
            .with_note("did you mean `to_string`?")
            .with_code("E0102");
        let v = diagnostic_json(&d, &sm);
        let fixes = v["suggested_fixes"].as_array().unwrap();
        assert_eq!(fixes.len(), 1);
        assert_eq!(fixes[0]["replacement"], "to_string");
        assert_eq!(fixes[0]["span"]["byte_start"], 24);
        assert_eq!(fixes[0]["span"]["byte_end"], 32);
    }

    #[test]
    fn json_explicit_fix_and_caps_pass_through() {
        let sm = sm_with("fn main() {}\n");
        let d = Diagnostic::error("call requires [fs:read]")
            .with_caps(vec!["fs:read".into()], vec!["fs:read".into()])
            .with_fix(Fix {
                message: "declare it".into(),
                span: Some(Span::new(0, 0, 0)),
                replacement: Some("@capabilities(fs:read)\n".into()),
            });
        let v = diagnostic_json(&d, &sm);
        assert_eq!(v["inferred_caps"], serde_json::json!(["fs:read"]));
        assert_eq!(v["missing_caps"], serde_json::json!(["fs:read"]));
        assert_eq!(v["suggested_fixes"][0]["replacement"], "@capabilities(fs:read)\n");
        assert_eq!(v["suggested_fixes"][0]["span"]["line"], 1);
    }

    #[test]
    fn json_strips_shadow_prefix() {
        let sm = sm_with("x\n");
        let d = Diagnostic::error("call to `__kry_shadow_len` failed")
            .with_note("see `__kry_shadow_len`");
        let v = diagnostic_json(&d, &sm);
        assert_eq!(v["message"], "call to `len` failed");
        assert_eq!(v["notes"][0], "see `len`");
    }

    fn fix_of(v: &serde_json::Value) -> (serde_json::Value, serde_json::Value) {
        let f = &v["suggested_fixes"][0];
        (f["span"].clone(), f["replacement"].clone())
    }

    #[test]
    fn did_you_mean_fix_narrows_to_the_misspelled_field() {
        // `p.nme`: the label covers the whole access, the edit only `nme`.
        let src = "fn main() {\n    println(p.nme)\n}\n";
        let sm = sm_with(src);
        let start = src.find("p.nme").unwrap() as u32;
        let d = Diagnostic::error("no field `nme` on type `P`")
            .with_label(Span::new(0, start, start + 5), "here")
            .with_note("did you mean `name`?");
        let (span, rep) = fix_of(&diagnostic_json(&d, &sm));
        assert_eq!(rep, "name");
        assert_eq!(span["byte_start"], start + 2);
        assert_eq!(span["byte_end"], start + 5);
    }

    #[test]
    fn did_you_mean_fix_keeps_the_receiver_and_call_of_a_method() {
        let src = "fn main() {\n    println(p.gret())\n}\n";
        let sm = sm_with(src);
        let start = src.find("p.gret()").unwrap() as u32;
        let d = Diagnostic::error("no method `gret` found for type `P`")
            .with_label(Span::new(0, start, start + 8), "here")
            .with_note("did you mean `greet`?");
        let (span, rep) = fix_of(&diagnostic_json(&d, &sm));
        assert_eq!(rep, "greet");
        assert_eq!(span["byte_start"], start + 2);
        assert_eq!(span["byte_end"], start + 6);
    }

    #[test]
    fn did_you_mean_without_the_name_in_the_span_is_advice_only() {
        let src = "use std::string::{upper}\n";
        let sm = sm_with(src);
        let d = Diagnostic::error("module `std::string` has no export `upper`")
            .with_label(Span::new(0, 0, 3), "here")
            .with_note("did you mean `to_upper`?");
        let (span, rep) = fix_of(&diagnostic_json(&d, &sm));
        assert!(span.is_null() && rep.is_null(), "{span} {rep}");
    }

    #[test]
    fn capability_insertion_moves_before_pub_and_async() {
        let src = "pub async fn load() -> str {\n    return \"\"\n}\n";
        let sm = sm_with(src);
        let at = src.find("fn load").unwrap() as u32;
        let d = Diagnostic::error("needs fs:read").with_fix(Fix {
            message: "add".into(),
            span: Some(Span::new(0, at, at)),
            replacement: Some("@capabilities(fs:read) ".into()),
        });
        let (span, rep) = fix_of(&diagnostic_json(&d, &sm));
        assert_eq!(rep, "@capabilities(fs:read) ");
        assert_eq!(span["byte_start"], 0);
        assert_eq!(span["byte_end"], 0);
    }

    #[test]
    fn fix_whose_span_is_unknown_has_no_replacement() {
        let sm = sm_with("x\n");
        let d = Diagnostic::error("needs fs:read").with_fix(Fix {
            message: "add".into(),
            span: Some(Span::new(1 << 20, 0, 0)),
            replacement: Some("@capabilities(fs:read) ".into()),
        });
        let (span, rep) = fix_of(&diagnostic_json(&d, &sm));
        assert!(span.is_null() && rep.is_null(), "{span} {rep}");
    }

    #[test]
    fn a_module_registered_at_its_id_has_spans() {
        // v1.6 D1: imported modules keep their process-wide ids (cached ASTs
        // carry them), so the map registers them at those ids.
        let mut sm = sm_with("fn main() {}\n");
        sm.add_file_at(1 << 20, "vendor/dep/src/dep.kry".into(), "pub fn f() {\n    g()\n}\n".into());
        assert_eq!(sm.get_file(1 << 20).map(|f| f.name.as_str()), Some("vendor/dep/src/dep.kry"));
        assert_eq!(sm.offset_to_line_col(1 << 20, 17), (2, 5));
        assert!(sm.get_file((1 << 20) + 1).is_none());
        let d = Diagnostic::error("x").with_label(Span::new(1 << 20, 17, 18), "here");
        let v = diagnostic_json(&d, &sm);
        assert_eq!(v["span"]["file"], "vendor/dep/src/dep.kry");
        assert_eq!(v["span"]["line"], 2);
        // A dense id still works beside it, and a later dense id is unaffected.
        assert_eq!(sm.add_file("b.kry".into(), "b".into()), 1);
    }

    #[test]
    fn summary_json_shape() {
        let v = summary_json(false, 2, 1, 3);
        assert_eq!(v["type"], "summary");
        assert_eq!(v["schema"], 1);
        assert_eq!(v["success"], false);
        assert_eq!(v["errors"], 2);
        assert_eq!(v["warnings"], 1);
        assert_eq!(v["shown"], 3);
    }
}
