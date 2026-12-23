use std::borrow::Cow;
use std::cell::RefCell;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rustc_hash::{FxHashMap, FxHashSet};
use tsrs_ast::SourceFile;
use tsrs_compiler::{new_compiler_host, new_program, Context, Program, ProgramOptions};
use tsrs_core::tspath::{self, Path};
use tsrs_core::{CompilerOptions, Tristate, P};
use tsrs_tsoptions::{ExtendedConfigCacheEntry, ParseConfigHost};
use tsrs_vfs::{bundled, cachedvfs, osvfs, FS};

use crate::config::{Config, EnabledRule, Severity};
use crate::engine::rule::{Ctx, Rule, RuleFix, RuleSuggestion, RuleVisitor};
use crate::engine::runner::lint_files;
use crate::suppressions::{line_starts, Suppressions, Suppressor};
use crate::utils::comment_at;

pub struct LintOptions {
    /// Absolute, normalized directory that config globs and printed paths are relative to.
    pub root: String,
    /// Absolute tsconfig paths.
    pub projects: Vec<String>,
    /// Files or directories to lint; empty means every file of the projects. Each is given as the absolute,
    /// normalized forms (without a trailing `/`) it may take in the projects' file names, the first one is printed.
    pub paths: Vec<Vec<String>>,
    pub fix: bool,
    /// Run only the rules set to `error` (`--quiet` without `--max-warnings`, like ESLint).
    pub errors_only: bool,
    /// Apply only the fixes of `error` diagnostics (`--quiet`).
    pub fix_errors_only: bool,
    /// Report `fast-lint-disable*` directives that suppressed nothing, as warnings. Skipped with `errors_only`: warn
    /// rules didn't run and warnings aren't shown.
    pub report_unused_disable_directives: bool,
}

#[derive(Debug, Clone)]
pub struct Diagnostic {
    /// Empty for a parsing error.
    pub rule: &'static str,
    /// A parsing error: the file's rules didn't run.
    pub fatal: bool,
    /// Byte offsets of the reported range.
    pub pos: u32,
    pub end: u32,
    pub severity: Severity,
    pub message_id: &'static str,
    pub message: String,
    pub line: u32,
    pub column: u32,
    pub end_line: u32,
    pub end_column: u32,
    pub fixes: Vec<RuleFix>,
    pub suggestions: Vec<RuleSuggestion>,
}

pub struct FileResult {
    /// Absolute, normalized path.
    pub path: String,
    pub diagnostics: Vec<Diagnostic>,
    /// The original text.
    pub source: &'static str,
    /// The fixed text, when `fix` is on and fixes were applied.
    pub fixed_text: Option<String>,
}

impl FileResult {
    /// The text that diagnostic positions and fix ranges refer to: the fixed text when fixes were applied.
    pub fn text(&self) -> &str {
        self.fixed_text.as_deref().unwrap_or(self.source)
    }
}

#[derive(Default)]
pub struct Timings {
    pub program: Duration,
    pub lint: Duration,
}

pub struct LintOutput {
    pub files: Vec<FileResult>,
    /// tsconfig and program diagnostics, as printable text.
    pub warnings: Vec<String>,
    pub linted_files: usize,
    pub timings: Timings,
}

/// The run's shared FS: one cache for config parsing and every program.
fn base_fs() -> Arc<dyn FS> {
    Arc::new(bundled::wrap_fs(cachedvfs::from(Arc::new(osvfs::fs()))))
}

/// What parsing a tsconfig reads from.
pub struct ParseHost {
    pub fs: Arc<dyn FS>,
    pub cwd: String,
}

impl ParseConfigHost for ParseHost {
    fn fs(&self) -> &dyn FS {
        &*self.fs
    }
    fn get_current_directory(&self) -> &str {
        &self.cwd
    }
}

/// The `extends` targets parsed so far, shared by the projects of a run.
#[derive(Default)]
struct ExtendedConfigCache {
    entries: Mutex<FxHashMap<Path, P<ExtendedConfigCacheEntry>>>,
}

impl ExtendedConfigCache {
    fn entries(&self) -> MutexGuard<'_, FxHashMap<Path, P<ExtendedConfigCacheEntry>>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl tsrs_tsoptions::ExtendedConfigCache for ExtendedConfigCache {
    fn get_extended_config(
        &self,
        file_name: &str,
        path: &Path,
        resolution_stack: &[Path],
        host: &dyn ParseConfigHost,
    ) -> P<ExtendedConfigCacheEntry> {
        let cached = self.entries().get(path).copied();
        // Not locked while parsing: a config that extends others comes back here.
        cached.unwrap_or_else(|| {
            let entry = tsrs_tsoptions::parse_extended_config(
                file_name,
                path.clone(),
                resolution_stack,
                host,
                Some(self),
            );
            *self.entries().entry(path.clone()).or_insert(entry)
        })
    }
}

/// tsconfig diagnostics that mean the project can't be loaded as written: a `files` entry or an `extends` target that
/// doesn't exist.
const FATAL_CONFIG_CODES: &[i32] = &[5083, 6053];

/// The diagnostic's message with its chain, one message per line.
fn message_text(d: P<tsrs_ast::Diagnostic>) -> String {
    let mut text = Vec::new();
    tsrs_compiler::diagnosticwriter::write_flattened_diagnostic_message(&mut text, d, "\n");
    String::from_utf8_lossy(&text).into_owned()
}

fn diagnostic_text(d: P<tsrs_ast::Diagnostic>) -> String {
    let message = message_text(d);
    match d.file() {
        Some(file) => format!("{}: TS{} {message}", file.file_name(), d.code()),
        None => format!("TS{} {message}", d.code()),
    }
}

/// Checkers per program: one per core, from 4 to 6. Each checker resolves the types its files need on its own, so more
/// of them (tsrs's default goes up to one per core) cost CPU and memory without shortening a lint run.
fn checker_count() -> i64 {
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    i64::try_from(cores).unwrap_or(6).clamp(4, 6)
}

pub fn run(config: &Config, opts: &LintOptions) -> Result<LintOutput, String> {
    let fs = base_fs();
    let host = ParseHost {
        fs: Arc::clone(&fs),
        cwd: opts.root.clone(),
    };
    let extended_configs: Arc<ExtendedConfigCache> = Arc::default();
    let mut output = LintOutput {
        files: Vec::new(),
        warnings: Vec::new(),
        linted_files: 0,
        timings: Timings::default(),
    };
    let mut selection = Selection {
        seen: FxHashSet::default(),
        paths: vec![PathMatch::None; opts.paths.len()],
        selected: 0,
    };

    let mut queue: Vec<String> = opts.projects.iter().rev().cloned().collect();
    let mut loaded: FxHashSet<String> = FxHashSet::default();
    while let Some(tsconfig) = queue.pop() {
        if !loaded.insert(tsconfig.clone()) {
            continue;
        }
        let start = Instant::now();
        let (parsed, parse_errors) = tsrs_tsoptions::get_parsed_command_line_of_config_file(
            &tsconfig,
            Some(&CompilerOptions {
                checkers: Some(checker_count()),
                ..CompilerOptions::default()
            }),
            None,
            &host,
            Some(&*extended_configs),
        );
        let Some(parsed_config) = parsed.map(P::new) else {
            let errors: Vec<String> = parse_errors.iter().map(|&d| diagnostic_text(d)).collect();
            return Err(format!("failed to load {tsconfig}:\n{}", errors.join("\n")));
        };
        let config_errors: Vec<P<tsrs_ast::Diagnostic>> = parse_errors
            .into_iter()
            .chain(parsed_config.get_config_file_parsing_diagnostics())
            .collect();
        if config_errors
            .iter()
            .any(|d| FATAL_CONFIG_CODES.contains(&d.code()))
        {
            let errors: Vec<String> = config_errors.iter().map(|&d| diagnostic_text(d)).collect();
            return Err(format!("failed to load {tsconfig}:\n{}", errors.join("\n")));
        }
        output
            .warnings
            .extend(config_errors.iter().map(|&d| diagnostic_text(d)));

        if parsed_config.file_names().is_empty()
            && !parsed_config.resolved_project_reference_paths().is_empty()
        {
            queue.extend(
                parsed_config
                    .resolved_project_reference_paths()
                    .iter()
                    .rev()
                    .cloned(),
            );
            continue;
        }

        let selected = select_files(
            parsed_config.file_names_by_path(),
            config,
            opts,
            &mut selection,
        );
        if selected.is_empty() {
            output.timings.program += start.elapsed();
            continue;
        }

        let dir = tspath::get_directory_path(&tsconfig);
        let compiler_host = new_compiler_host(
            &dir,
            Arc::clone(&fs),
            &bundled::lib_path(),
            Some(extended_configs.clone()),
            None,
            None,
        );
        let mut popts = ProgramOptions::new(parsed_config, compiler_host);
        popts.use_source_of_project_reference = true;
        popts.single_threaded = Tristate::False;
        let program = new_program(&Context::default(), popts).map_err(|e| e.to_string())?;
        let program_errors = program.get_program_diagnostics();
        if program_errors
            .iter()
            .any(|d| FATAL_CONFIG_CODES.contains(&d.code()))
        {
            let errors: Vec<String> = program_errors.iter().map(|&d| diagnostic_text(d)).collect();
            return Err(format!("failed to load {tsconfig}:\n{}", errors.join("\n")));
        }
        output
            .warnings
            .extend(program_errors.iter().map(|&d| diagnostic_text(d)));
        program.bind_source_files();
        output.timings.program += start.elapsed();

        let start = Instant::now();
        let mut groups: FxHashMap<&[EnabledRule], Vec<P<SourceFile>>> = FxHashMap::default();
        for &file in program.source_files() {
            let Some(rules) = selected.get(file.path()) else {
                continue;
            };
            output.linted_files += 1;
            if !file.diagnostics().is_empty() {
                output.files.push(parsing_error(file));
                continue;
            }
            if !rules.is_empty() {
                groups.entry(rules.as_slice()).or_default().push(file);
            }
        }
        let mut groups: Vec<_> = groups.into_iter().collect();
        groups.sort_by(|a, b| a.0.cmp(b.0));
        for (rules, group) in &groups {
            output.files.extend(lint_group(
                program,
                group,
                rules,
                opts,
                &mut output.warnings,
            )?);
        }
        output.timings.lint += start.elapsed();
    }

    let mut unmatched = Vec::new();
    for (forms, state) in opts.paths.iter().zip(&selection.paths) {
        let path = forms.first().map_or("", String::as_str);
        match state {
            PathMatch::None => unmatched.push(display_path(&opts.root, path)),
            PathMatch::Ignored if std::path::Path::new(path).is_file() => {
                output.warnings.push(format!(
                    "{}: file ignored: it matches `ignores`, is a declaration file or is in node_modules",
                    display_path(&opts.root, path)
                ));
            }
            PathMatch::Ignored => {
                return Err(format!(
                    "all files matched by {} are ignored",
                    display_path(&opts.root, path)
                ));
            }
            PathMatch::Selected => {}
        }
    }
    if !unmatched.is_empty() {
        return Err(format!("no project files match {}", unmatched.join(", ")));
    }
    if selection.selected == 0 && opts.paths.is_empty() {
        return Err(format!(
            "no files to lint: every file of {} is ignored or the projects are empty",
            opts.projects
                .iter()
                .map(|p| display_path(&opts.root, p))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    output.files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(output)
}

/// `path` relative to `root`, with `..` segments when it is outside, for config globs.
pub fn relative_path<'a>(root: &str, path: &'a str) -> Cow<'a, str> {
    if let Some(rest) = path
        .strip_prefix(root.trim_end_matches('/'))
        .and_then(|rest| rest.strip_prefix('/'))
    {
        return Cow::Borrowed(rest);
    }
    let options = tspath::ComparePathsOptions {
        use_case_sensitive_file_names: true,
        current_directory: root.to_string(),
    };
    if tspath::get_root_length(root) == 0 || tspath::get_root_length(path) == 0 {
        return Cow::Borrowed(path);
    }
    Cow::Owned(tspath::get_relative_path_from_directory(
        root, path, &options,
    ))
}

/// `path` relative to `root` when it is inside, else as is: for messages.
fn display_path<'a>(root: &str, path: &'a str) -> &'a str {
    path.strip_prefix(root.trim_end_matches('/'))
        .and_then(|rest| rest.strip_prefix('/'))
        .unwrap_or(path)
}

/// Whether `file_name` is a path argument (any of its forms) or in it. A form has no trailing `/` unless it is a
/// root (`/`, `c:/`).
fn is_under(file_name: &str, forms: &[String]) -> bool {
    forms.iter().any(|path| {
        file_name
            .strip_prefix(path.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || path.ends_with('/'))
    })
}

/// How a path argument matched the project files.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PathMatch {
    None,
    /// Only files that aren't linted: ignored, declaration or node_modules files.
    Ignored,
    Selected,
}

/// File selection state shared by every project of a run.
struct Selection {
    /// Files already selected by an earlier project, linted only once.
    seen: FxHashSet<String>,
    /// How each path argument matched.
    paths: Vec<PathMatch>,
    /// Files selected and not ignored, including those with every rule off.
    selected: usize,
}

/// The project's root files to lint, with the rules enabled for each.
fn select_files(
    root_files: &FxHashMap<Path, String>,
    config: &Config,
    opts: &LintOptions,
    selection: &mut Selection,
) -> FxHashMap<Path, Vec<EnabledRule>> {
    let mut selected = FxHashMap::default();
    for (path, file_name) in root_files {
        if !opts.paths.is_empty() && !opts.paths.iter().any(|p| is_under(file_name, p)) {
            continue;
        }
        let relative = relative_path(&opts.root, file_name);
        let skipped = tspath::is_declaration_file_name(file_name)
            || relative.split('/').any(|segment| segment == "node_modules")
            || config.is_ignored(&relative);
        for (p, state) in opts.paths.iter().zip(selection.paths.iter_mut()) {
            if is_under(file_name, p) {
                if !skipped {
                    *state = PathMatch::Selected;
                } else if *state == PathMatch::None {
                    *state = PathMatch::Ignored;
                }
            }
        }
        if skipped || !selection.seen.insert(file_name.clone()) {
            continue;
        }
        selection.selected += 1;
        let mut rules = config.rules_for(&relative);
        if opts.errors_only {
            rules.retain(|r| r.severity == Severity::Error);
        }
        selected.insert(path.clone(), rules);
    }
    selected
}

/// The result of a file with a syntax error: like ESLint, a fatal "Parsing error" and no rule diagnostics.
fn parsing_error(file: P<SourceFile>) -> FileResult {
    let diagnostics = file
        .diagnostics()
        .first()
        .map(|&d| {
            let pos = d.pos().unwrap_or(0);
            let (line, column) = line_col(file, i32::try_from(pos).unwrap_or(0));
            Diagnostic {
                rule: "",
                fatal: true,
                pos,
                end: pos,
                severity: Severity::Error,
                message_id: "",
                message: format!("Parsing error: {}", message_text(d)),
                line,
                column,
                end_line: line,
                end_column: column,
                fixes: Vec::new(),
                suggestions: Vec::new(),
            }
        })
        .into_iter()
        .collect();
    FileResult {
        path: file.file_name().to_string(),
        diagnostics,
        source: file.text(),
        fixed_text: None,
    }
}

thread_local! {
    /// The file this thread is linting, for the panic hook to name it.
    static CURRENT_FILE: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// The file the current thread is linting, if any.
pub fn current_file() -> Option<String> {
    CURRENT_FILE.with(|file| file.borrow().clone())
}

/// A rule that records the file it is created for, so a panic in a rule or the checker names the file.
struct Tracked(&'static dyn Rule);

impl Rule for Tracked {
    fn name(&self) -> &'static str {
        self.0.name()
    }
    fn create_visitor(&'static self, ctx: &mut Ctx) -> Box<dyn RuleVisitor> {
        CURRENT_FILE.with(|file| {
            let name = ctx.file.file_name();
            let mut file = file.borrow_mut();
            if file.as_deref() != Some(name) {
                *file = Some(name.to_string());
            }
        });
        self.0.create_visitor(ctx)
    }
}

fn create_rules(rules: &[EnabledRule]) -> Vec<&'static dyn Rule> {
    rules
        .iter()
        .filter_map(|r| {
            let options: Option<serde_json::Value> = r
                .options
                .as_deref()
                .and_then(|o| serde_json::from_str(o).ok());
            crate::rules::create_rule(r.name, options.as_ref())
                .ok()
                .map(|rule| -> &'static dyn Rule { Box::leak(Box::new(Tracked(Box::leak(rule)))) })
        })
        .collect()
}

/// Whether the file on disk is UTF-8 (with or without a BOM): only then can fixed text be written back, since other
/// encodings were decoded to text lossily.
fn is_utf8_file(path: &str) -> bool {
    std::fs::read(path).is_ok_and(|bytes| {
        std::str::from_utf8(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes)).is_ok()
    })
}

fn lint_group(
    program: &'static Program,
    files: &[P<SourceFile>],
    rules: &[EnabledRule],
    lint_opts: &LintOptions,
    warnings: &mut Vec<String>,
) -> Result<Vec<FileResult>, String> {
    let rule_instances = create_rules(rules);
    let severities: FxHashMap<&str, Severity> =
        rules.iter().map(|r| (r.name, r.severity)).collect();
    let reported = lint_files(program, files, &rule_instances)?;

    let report_unused = lint_opts.report_unused_disable_directives && !lint_opts.errors_only;
    let ran: Vec<&str> = rules.iter().map(|r| r.name).collect();
    let mut results = Vec::new();
    for (&file, mut reported) in files.iter().zip(reported) {
        if reported.is_empty() && !report_unused {
            continue;
        }
        reported.sort_by_key(|d| (d.pos, d.end));
        let text = file.text();
        let suppressions = Suppressions::parse(text, |pos| {
            let (start, end, is_block) = comment_at(file, u32::try_from(pos).ok()?)?;
            Some((start as usize, end as usize, is_block))
        });
        let mut used: FxHashSet<Suppressor> = FxHashSet::default();
        let mut diagnostics: Vec<Diagnostic> = reported
            .into_iter()
            .filter_map(|d| {
                let (line, column) = line_col(file, d.pos);
                if let Some(suppressor) =
                    suppressions.suppressed_by(d.rule_name, d.pos as usize, line as usize)
                {
                    used.insert(suppressor);
                    return None;
                }
                let (end_line, end_column) = line_col(file, d.end);
                Some(Diagnostic {
                    rule: d.rule_name,
                    fatal: false,
                    pos: u32::try_from(d.pos).unwrap_or(0),
                    end: u32::try_from(d.end).unwrap_or(0),
                    severity: severities
                        .get(d.rule_name)
                        .copied()
                        .unwrap_or(Severity::Error),
                    message_id: d.message.id,
                    message: d.message.description,
                    line,
                    column,
                    end_line,
                    end_column,
                    fixes: d.fixes,
                    suggestions: d.suggestions,
                })
            })
            .collect();
        if report_unused {
            for unused in suppressions.unused(&used, &ran) {
                let pos = u32::try_from(unused.pos).unwrap_or(0);
                let (line, column) = line_col(file, i32::try_from(pos).unwrap_or(0));
                diagnostics.push(Diagnostic {
                    rule: "",
                    fatal: false,
                    pos,
                    end: pos,
                    severity: Severity::Warn,
                    message_id: "",
                    message: unused.message,
                    line,
                    column,
                    end_line: line,
                    end_column: column,
                    fixes: Vec::new(),
                    suggestions: Vec::new(),
                });
            }
            diagnostics.sort_by_key(|d| (d.pos, d.end));
        }
        if diagnostics.is_empty() {
            continue;
        }
        let has_fixes = diagnostics.iter().any(|d| !d.fixes.is_empty());
        let fixed_text = if lint_opts.fix && has_fixes {
            if is_utf8_file(file.file_name()) {
                apply_fixes(text, &mut diagnostics, lint_opts.fix_errors_only)
            } else {
                warnings.push(format!(
                    "{}: not fixed, the file isn't UTF-8",
                    file.file_name()
                ));
                None
            }
        } else {
            None
        };
        results.push(FileResult {
            path: file.file_name().to_string(),
            diagnostics,
            source: text,
            fixed_text,
        });
    }
    Ok(results)
}

/// A replacement applied to the text: the original byte range and its new text.
struct Edit {
    pos: u32,
    end: u32,
    len: u32,
    text: String,
}

/// Maps an offset of the original text to the fixed text. `None` when it falls strictly inside a replaced range.
fn map_offset(edits: &[Edit], offset: u32) -> Option<u32> {
    let mut delta: i64 = 0;
    for edit in edits {
        if offset <= edit.pos {
            break;
        }
        if offset < edit.end {
            return None;
        }
        delta += i64::from(edit.len) - i64::from(edit.end - edit.pos);
    }
    u32::try_from(i64::from(offset) + delta).ok()
}

/// Maps a diagnostic's range to the fixed text. A range inside a replaced range is found in the replacement text,
/// which keeps it when an enclosing call or operator was removed (`String(Number(o))` fixed to `Number(o)`), else it
/// collapses to the replacement's start.
fn map_range(text: &str, edits: &[Edit], pos: u32, end: u32) -> (u32, u32) {
    if let (Some(mapped_pos), Some(mapped_end)) = (map_offset(edits, pos), map_offset(edits, end)) {
        return (mapped_pos, mapped_end.max(mapped_pos));
    }
    let Some(edit) = edits.iter().find(|e| e.pos <= pos && pos < e.end) else {
        let mapped_pos = map_offset(edits, pos).unwrap_or(0);
        return (mapped_pos, mapped_pos);
    };
    let start = map_offset(edits, edit.pos).unwrap_or(0);
    let original = text
        .get(pos as usize..end as usize)
        .filter(|original| !original.is_empty() && end <= edit.end);
    let relative = i64::from(pos - edit.pos);
    let found = original.and_then(|original| {
        edit.text
            .match_indices(original)
            .map(|(index, _)| index)
            .min_by_key(|&index| (i64::try_from(index).unwrap_or(i64::MAX) - relative).abs())
            .map(|index| (index, original.len()))
    });
    match found {
        Some((index, len)) => {
            let mapped_pos = start + u32::try_from(index).unwrap_or(0);
            (mapped_pos, mapped_pos + u32::try_from(len).unwrap_or(0))
        }
        None => (start, start),
    }
}

/// Moves fixes to the fixed text. `None` when one overlaps or encloses an applied edit: its text was computed from the
/// original text and would undo or duplicate the edit.
fn map_fixes(edits: &[Edit], fixes: &[RuleFix]) -> Option<Vec<RuleFix>> {
    fixes
        .iter()
        .map(|f| {
            let (pos, end) = (u32::try_from(f.pos).ok()?, u32::try_from(f.end).ok()?);
            if edits
                .iter()
                .any(|e| e.pos < end && pos < e.end.max(e.pos + 1))
            {
                return None;
            }
            let pos = map_offset(edits, pos)?;
            let end = map_offset(edits, end)?;
            Some(RuleFix {
                pos: i32::try_from(pos).ok()?,
                end: i32::try_from(end).ok()?,
                ..f.clone()
            })
        })
        .collect()
}

/// Applies the non-overlapping autofixes (only those of errors when `errors_only`) in position order and drops the
/// diagnostics they fixed. The remaining diagnostics are moved to their place in the fixed text; their fixes and
/// suggestions that overlapped an applied fix are dropped. Returns the new text when anything changed.
fn apply_fixes(text: &str, diagnostics: &mut Vec<Diagnostic>, errors_only: bool) -> Option<String> {
    let mut order: Vec<usize> = (0..diagnostics.len())
        .filter(|&i| {
            diagnostics.get(i).is_some_and(|d| {
                !d.fixes.is_empty() && (!errors_only || d.severity == Severity::Error)
            })
        })
        .collect();
    if order.is_empty() {
        return None;
    }
    for d in diagnostics.iter_mut() {
        d.fixes.sort_by_key(|f| (f.pos, f.end));
    }
    let span = |d: &Diagnostic| {
        (
            d.fixes.first().map_or(0, |f| f.pos),
            d.fixes.last().map_or(0, |f| f.end),
        )
    };
    order.sort_by_key(|&i| diagnostics.get(i).map(span));

    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut applied = vec![false; diagnostics.len()];
    let mut edits: Vec<Edit> = Vec::new();
    for i in order {
        let Some(d) = diagnostics.get(i) else {
            continue;
        };
        let (start, _) = span(d);
        if (start as usize) < last {
            continue;
        }
        for f in &d.fixes {
            out.push_str(text.get(last..f.pos as usize).unwrap_or_default());
            out.push_str(&f.text);
            last = f.end as usize;
            edits.push(Edit {
                pos: u32::try_from(f.pos).unwrap_or(0),
                end: u32::try_from(f.end).unwrap_or(0),
                len: u32::try_from(f.text.len()).unwrap_or(u32::MAX),
                text: f.text.clone(),
            });
        }
        if let Some(a) = applied.get_mut(i) {
            *a = true;
        }
    }
    out.push_str(text.get(last..).unwrap_or_default());

    let mut index = 0;
    diagnostics.retain(|_| {
        let keep = !applied.get(index).copied().unwrap_or(false);
        index += 1;
        keep
    });

    let starts = line_starts(&out);
    for d in diagnostics.iter_mut() {
        let (pos, end) = map_range(text, &edits, d.pos, d.end);
        d.pos = pos;
        d.end = end;
        (d.line, d.column) = text_line_col(&out, &starts, pos);
        (d.end_line, d.end_column) = text_line_col(&out, &starts, end);
        d.fixes = map_fixes(&edits, &d.fixes).unwrap_or_default();
        d.suggestions = std::mem::take(&mut d.suggestions)
            .into_iter()
            .filter_map(|s| {
                Some(RuleSuggestion {
                    fixes: map_fixes(&edits, &s.fixes)?,
                    ..s
                })
            })
            .collect();
    }
    Some(out)
}

/// 1-based line and UTF-16 column of byte offset `pos` in `text`.
fn text_line_col(text: &str, starts: &[usize], pos: u32) -> (u32, u32) {
    let pos = pos as usize;
    let line = starts.partition_point(|&s| s <= pos).max(1);
    let line_start = starts.get(line - 1).copied().unwrap_or(0);
    let column = text
        .get(line_start..pos)
        .map_or(0, |prefix| prefix.encode_utf16().count());
    (
        u32::try_from(line).unwrap_or(u32::MAX),
        u32::try_from(column + 1).unwrap_or(u32::MAX),
    )
}

fn line_col(file: P<SourceFile>, pos: i32) -> (u32, u32) {
    let (line, col) = tsrs_scanner::get_ecma_line_and_utf16_character_of_position(
        &*file,
        u32::try_from(pos).unwrap_or(0),
    );
    (u32::try_from(line + 1).unwrap_or(u32::MAX), col + 1)
}
