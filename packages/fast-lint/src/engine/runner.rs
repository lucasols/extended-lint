//! Runs rules over the files of a program.

use std::cell::RefCell;
use std::sync::{Mutex, PoisonError};

use tsrs_ast::{self as ast, Kind, Node, SourceFile};
use tsrs_checker::Checker;
use tsrs_compiler::{Context, Program};
use tsrs_core::P;

use super::rule::{Ctx, Listener, ReportedDiagnostic, Rule, RuleVisitor};

/// Lints `files` of `program` with `rules`, on one thread per checker of the program. Returns the diagnostics of each
/// file, in the order of `files`.
///
/// Each file is linted by the checker that tsrs assigned to it: by import-graph locality with the fast preset, so a
/// checker resolves the types of its part of the program instead of nearly all of them.
pub fn lint_files(
    program: &'static Program,
    files: &[P<SourceFile>],
    rules: &[&'static dyn Rule],
) -> Result<Vec<Vec<ReportedDiagnostic>>, String> {
    let results: Vec<Mutex<Vec<ReportedDiagnostic>>> =
        files.iter().map(|_| Mutex::default()).collect();
    let linted =
        program.for_each_checker_group(&Context::default(), files, |checker, index, file| {
            let diagnostics = lint_file(checker, program, file, rules);
            if let Some(result) = results.get(index) {
                *result.lock().unwrap_or_else(PoisonError::into_inner) = diagnostics;
            }
        });
    if !linted {
        return Err("internal error: the program has no checker pool".to_string());
    }
    Ok(results
        .into_iter()
        .map(|result| result.into_inner().unwrap_or_else(PoisonError::into_inner))
        .collect())
}

/// The indices of the rules listening to each `Listener::slot`.
#[derive(Default)]
struct Dispatch {
    slots: Vec<Vec<usize>>,
    used: Vec<usize>,
}

impl Dispatch {
    fn add(&mut self, listener: Listener, rule_index: usize) {
        self.slots.resize_with(Listener::SLOTS, Vec::new);
        let slot = listener.slot();
        if let Some(rules) = self.slots.get_mut(slot) {
            if rules.is_empty() {
                self.used.push(slot);
            }
            rules.push(rule_index);
        }
    }

    fn clear(&mut self) {
        for slot in self.used.drain(..) {
            if let Some(rules) = self.slots.get_mut(slot) {
                rules.clear();
            }
        }
    }
}

thread_local! {
    /// The thread's dispatch table, reused across files.
    static DISPATCH: RefCell<Dispatch> = RefCell::default();
}

fn lint_file(
    checker: &mut Checker,
    program: &'static Program,
    file: P<SourceFile>,
    rules: &[&'static dyn Rule],
) -> Vec<ReportedDiagnostic> {
    let mut out = Vec::new();
    // Taken, so a rule that panics doesn't leave its listeners in the table.
    let mut dispatch = DISPATCH.take();
    let mut visitors = Vec::with_capacity(rules.len());
    for (index, rule) in rules.iter().enumerate() {
        let visitor = rule.create_visitor(&mut Ctx {
            checker,
            program,
            file,
            rule_name: rule.name(),
            out: &mut out,
        });
        for &listener in visitor.listeners() {
            dispatch.add(listener, index);
        }
        visitors.push((rule.name(), visitor));
    }
    let mut walker = Walker {
        dispatch: &dispatch,
        checker,
        program,
        file,
        visitors,
        out: &mut out,
    };
    walker.visit_children(file.as_node());
    dispatch.clear();
    DISPATCH.set(dispatch);
    out
}

struct Walker<'a> {
    dispatch: &'a Dispatch,
    checker: &'a mut Checker,
    program: &'static Program,
    file: P<SourceFile>,
    visitors: Vec<(&'static str, Box<dyn RuleVisitor>)>,
    out: &'a mut Vec<ReportedDiagnostic>,
}

impl Walker<'_> {
    fn run(&mut self, listener: Listener, node: P<Node>) {
        let Some(rules) = self.dispatch.slots.get(listener.slot()) else {
            return;
        };
        for &index in rules {
            let Some((rule_name, visitor)) = self.visitors.get_mut(index) else {
                continue;
            };
            let mut ctx = Ctx {
                checker: self.checker,
                program: self.program,
                file: self.file,
                rule_name,
                out: self.out,
            };
            visitor.visit(&mut ctx, listener, node);
        }
    }

    fn visit_children(&mut self, node: P<Node>) {
        node.for_each_child(&mut |child| {
            self.visit(child);
            false
        });
    }

    fn visit(&mut self, node: P<Node>) {
        let kind = node.kind();
        self.run(Listener::Enter(kind), node);
        if matches!(kind, Kind::ForInStatement | Kind::ForOfStatement) {
            let statement = node.as_for_in_or_of_statement();
            if let Some(await_modifier) = statement.await_modifier() {
                self.visit(await_modifier);
            }
            self.visit_pattern(statement.initializer());
            self.visit(statement.expression());
            self.visit(statement.statement());
        } else if ast::is_assignment_expression(node, true) {
            self.visit_assignment(node);
        } else {
            self.visit_children(node);
        }
    }

    fn visit_assignment(&mut self, node: P<Node>) {
        let assignment = node.as_binary_expression();
        self.visit_pattern(assignment.left);
        self.visit(assignment.operator_token);
        self.visit(assignment.right());
    }

    /// Visits a node in an assignment target.
    fn visit_pattern(&mut self, node: P<Node>) {
        let kind = node.kind();
        self.run(Listener::Enter(kind), node);
        self.run(Listener::Pattern(kind), node);
        match kind {
            Kind::ArrayLiteralExpression => {
                for &element in node.elements() {
                    self.visit_pattern(element);
                }
            }
            Kind::ObjectLiteralExpression => {
                for &property in node.properties() {
                    self.visit_pattern(property);
                }
            }
            Kind::SpreadElement | Kind::SpreadAssignment => {
                if let Some(expression) = node.expression() {
                    self.visit_pattern(expression);
                }
            }
            Kind::PropertyAssignment => {
                if let Some(name) = node.name() {
                    self.visit(name);
                }
                if let Some(value) = node.initializer() {
                    self.visit_pattern(value);
                }
            }
            _ if ast::is_assignment_expression(node, true) => self.visit_assignment(node),
            _ => self.visit_children(node),
        }
    }
}
