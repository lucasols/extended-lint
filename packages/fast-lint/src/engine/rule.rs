//! What a rule implements (`Rule`, `RuleVisitor`), and what it reports through (`Ctx`).
//!
//! A `Rule` is created once per run with its options. It creates a `RuleVisitor` per file, which holds the
//! file-local state.

use tsrs_ast::{Kind, Node, SourceFile};
use tsrs_checker::Checker;
use tsrs_compiler::Program;
use tsrs_core::P;

use crate::utils::{pos_i32, trim_node_text_range};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Listener {
    /// Every node of the kind.
    Enter(Kind),
    /// Nodes of the kind in a destructuring assignment's target (`[a, { b }] = value`), called after `Enter`.
    Pattern(Kind),
}

const KIND_SLOTS: usize = 1000;

impl Listener {
    pub(super) const SLOTS: usize = 2 * KIND_SLOTS;

    /// The listener's index in a dispatch table of `SLOTS` entries.
    pub(super) fn slot(self) -> usize {
        let (base, kind) = match self {
            Listener::Enter(kind) => (0, kind),
            Listener::Pattern(kind) => (KIND_SLOTS, kind),
        };
        base + kind as i16 as usize
    }
}

#[derive(Clone, Debug)]
pub struct RuleMessage {
    pub id: &'static str,
    pub description: String,
}

impl RuleMessage {
    pub fn new(id: &'static str, description: impl Into<String>) -> RuleMessage {
        RuleMessage {
            id,
            description: description.into(),
        }
    }
}

/// Replaces the range `pos..end` with `text`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleFix {
    pub text: String,
    pub pos: i32,
    pub end: i32,
}

#[derive(Clone, Debug)]
pub struct RuleSuggestion {
    pub message: RuleMessage,
    pub fixes: Vec<RuleFix>,
}

/// A diagnostic as a rule builds it.
#[derive(Clone, Debug)]
pub struct RuleDiagnostic {
    pub pos: i32,
    pub end: i32,
    pub message: RuleMessage,
}

/// A diagnostic with its rule, fixes and suggestions.
#[derive(Clone, Debug)]
pub struct ReportedDiagnostic {
    pub rule_name: &'static str,
    pub pos: i32,
    pub end: i32,
    pub message: RuleMessage,
    pub fixes: Vec<RuleFix>,
    pub suggestions: Vec<RuleSuggestion>,
}

/// The context of a rule running on a file.
pub struct Ctx<'a> {
    pub checker: &'a mut Checker,
    pub program: &'static Program,
    pub file: P<SourceFile>,
    pub(super) rule_name: &'static str,
    pub(super) out: &'a mut Vec<ReportedDiagnostic>,
}

impl Ctx<'_> {
    pub fn text(&self) -> &'static str {
        self.file.text()
    }

    /// The node's range without its leading trivia.
    pub fn trim(&self, node: P<Node>) -> (i32, i32) {
        trim_node_text_range(self.file, node)
    }

    fn emit(&mut self, d: RuleDiagnostic, fixes: Vec<RuleFix>, suggestions: Vec<RuleSuggestion>) {
        self.out.push(ReportedDiagnostic {
            rule_name: self.rule_name,
            pos: d.pos,
            end: d.end,
            message: d.message,
            fixes,
            suggestions,
        });
    }

    pub fn report_diagnostic(&mut self, d: RuleDiagnostic) {
        self.emit(d, Vec::new(), Vec::new());
    }

    pub fn report_diagnostic_with_fixes(
        &mut self,
        d: RuleDiagnostic,
        fixes: impl FnOnce(&mut Self) -> Vec<RuleFix>,
    ) {
        let fixes = fixes(self);
        self.emit(d, fixes, Vec::new());
    }

    pub fn report_diagnostic_with_suggestions(
        &mut self,
        d: RuleDiagnostic,
        suggestions: impl FnOnce(&mut Self) -> Vec<RuleSuggestion>,
    ) {
        let suggestions = suggestions(self);
        self.emit(d, Vec::new(), suggestions);
    }

    pub fn report_range(&mut self, pos: i32, end: i32, message: RuleMessage) {
        self.report_diagnostic(RuleDiagnostic { pos, end, message });
    }

    pub fn report_node(&mut self, node: P<Node>, message: RuleMessage) {
        let (pos, end) = self.trim(node);
        self.report_range(pos, end, message);
    }

    pub fn report_node_with_fixes(
        &mut self,
        node: P<Node>,
        message: RuleMessage,
        fixes: impl FnOnce(&mut Self) -> Vec<RuleFix>,
    ) {
        let (pos, end) = self.trim(node);
        self.report_diagnostic_with_fixes(RuleDiagnostic { pos, end, message }, fixes);
    }

    pub fn report_node_with_suggestions(
        &mut self,
        node: P<Node>,
        message: RuleMessage,
        suggestions: impl FnOnce(&mut Self) -> Vec<RuleSuggestion>,
    ) {
        let (pos, end) = self.trim(node);
        self.report_diagnostic_with_suggestions(RuleDiagnostic { pos, end, message }, suggestions);
    }

    pub fn fix_insert_after(&self, node: P<Node>, text: impl Into<String>) -> RuleFix {
        let end = pos_i32(node.end());
        self.fix_replace_range(end, end, text)
    }

    pub fn fix_replace(&self, node: P<Node>, text: impl Into<String>) -> RuleFix {
        let (pos, end) = self.trim(node);
        self.fix_replace_range(pos, end, text)
    }

    pub fn fix_replace_range(&self, pos: i32, end: i32, text: impl Into<String>) -> RuleFix {
        RuleFix {
            text: text.into(),
            pos,
            end,
        }
    }

    pub fn fix_remove_range(&self, pos: i32, end: i32) -> RuleFix {
        self.fix_replace_range(pos, end, "")
    }
}

/// The state of a rule for a file.
pub trait RuleVisitor {
    fn listeners(&self) -> &[Listener];
    fn visit(&mut self, ctx: &mut Ctx, listener: Listener, node: P<Node>);
}

/// A rule with its options, shared by every thread.
pub trait Rule: Send + Sync {
    fn name(&self) -> &'static str;
    fn create_visitor(&'static self, ctx: &mut Ctx) -> Box<dyn RuleVisitor>;
}
