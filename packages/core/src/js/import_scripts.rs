// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! The literal URLs a classic worker script passes to `importScripts`, found with Boa's parser
//! so the engine can fetch them before V8 runs the script.

use std::ops::ControlFlow;

use boa_engine::ast::expression::access::{PropertyAccess, PropertyAccessField};
use boa_engine::ast::expression::literal::{LiteralKind, TemplateElement};
use boa_engine::ast::expression::Call;
use boa_engine::ast::scope::Scope;
use boa_engine::ast::visitor::{VisitWith, Visitor};
use boa_engine::ast::{Expression, Script as AstScript};
use boa_engine::interner::{Interner, Sym};
use boa_engine::Script;

// Leave the rest of the 1 MiB wasm stack for the walks over the parsed tree.
// The nesting depth this permits varies with parser frame sizes and syntax.
const STACK_BUDGET: usize = 768 * 1024;

/// The string-literal arguments of each `importScripts(...)` or `<object>.importScripts(...)`
/// call, in source order, up to the first argument of any other kind. A script that does not
/// parse, or nests deeper than the stack budget allows, gives none.
pub(crate) fn import_scripts_literals(source: &str) -> Vec<String> {
    // Opaque call keeps wasm-opt's one-caller inline from folding the parser,
    // the interner and the AST walk back into the export wrapper's frame.
    let f: fn(&str) -> Vec<String> = find_import_scripts_literals;
    std::hint::black_box(f)(source)
}

// The interner must outlive parse and walk, so it lives here: 120 B plus the 104 B
// `default()` temporary the unwind path keeps alive. Boxing it measured larger (240 B),
// because `Box::new` adds a 120 B copy slot beside that temporary.
#[inline(never)]
fn find_import_scripts_literals(source: &str) -> Vec<String> {
    let mut interner = Interner::default();
    let Some(script) = parse_script(source, &mut interner) else {
        return Vec::new();
    };
    let name = import_scripts_name(&mut interner);
    let mut finder = Finder {
        interner: &interner,
        name,
        urls: Vec::new(),
    };
    walk_script(&mut finder, &script);
    finder.urls
}

// Keeps `Scope::new_global` and the parse error's drop glue out of the caller's frame.
#[inline(never)]
fn parse_script(source: &str, interner: &mut Interner) -> Option<AstScript> {
    Script::parse_ast_bytes(
        source.as_bytes(),
        STACK_BUDGET,
        &Scope::new_global(),
        interner,
    )
    .ok()
}

// Interning the name inlines the whole interner growth path; give it its own frame.
#[inline(never)]
fn import_scripts_name(interner: &mut Interner) -> Sym {
    interner.get_or_intern("importScripts")
}

#[inline(never)]
fn walk_script(finder: &mut Finder<'_>, script: &AstScript) {
    let _ = finder.visit_script(script);
}

struct Finder<'i> {
    interner: &'i Interner,
    name: Sym,
    urls: Vec<String>,
}

impl Finder<'_> {
    fn names_import_scripts(&self, callee: &Expression) -> bool {
        match callee {
            Expression::Identifier(id) => id.sym() == self.name,
            Expression::PropertyAccess(PropertyAccess::Simple(access)) => {
                matches!(access.field(), PropertyAccessField::Const(id) if id.sym() == self.name)
            }
            _ => false,
        }
    }

    fn literal(&self, argument: &Expression) -> Option<String> {
        let sym = match argument {
            Expression::Literal(literal) => match literal.kind() {
                LiteralKind::String(sym) => *sym,
                _ => return None,
            },
            Expression::TemplateLiteral(template) => match template.elements() {
                [TemplateElement::String(sym)] => *sym,
                _ => return None,
            },
            _ => return None,
        };
        Some(self.interner.resolve_expect(sym).to_string())
    }
}

impl<'ast> Visitor<'ast> for Finder<'_> {
    type BreakTy = ();

    fn visit_call(&mut self, node: &'ast Call) -> ControlFlow<()> {
        if self.names_import_scripts(node.function()) {
            for argument in node.args() {
                let Some(url) = self.literal(argument) else {
                    break;
                };
                self.urls.push(url);
            }
        }
        node.visit_with(self)
    }
}
