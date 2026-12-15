// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

use boa_engine::{ast, gc, parser, Context, Script, Source};
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
pub struct BoaPhase {
    source: String,
    context: Option<Context>,
    syntax: Option<(ast::Script, ast::SourceText)>,
    script: Option<Script>,
    inputs: Vec<Vec<u8>>,
    packed: Vec<Box<[u8]>>,
    value: Option<boa_engine::JsValue>,
}

// Each sample owns its context. A panic fails the sample and the runner
// discards the handle instead of resuming a partially mutated interpreter.
impl std::panic::RefUnwindSafe for BoaPhase {}

#[wasm_bindgen]
impl BoaPhase {
    #[wasm_bindgen(constructor)]
    pub fn new(source: String) -> Self {
        Self {
            source,
            context: None,
            syntax: None,
            script: None,
            inputs: Vec::new(),
            packed: Vec::new(),
            value: None,
        }
    }

    pub fn context(&mut self) {
        self.context = Some(Context::default());
    }

    pub fn lex(&mut self) -> Result<usize, JsValue> {
        let ctx = self.context.as_mut().unwrap();
        parser::lexer::ks_lex(self.source.as_bytes(), ctx.interner_mut())
            .map_err(|e| JsValue::from_str(&e.to_string()))
    }

    pub fn syntax(&mut self) -> Result<(), JsValue> {
        let ctx = self.context.as_mut().unwrap();
        let mut parser = parser::Parser::new(Source::from_bytes(&self.source));
        self.syntax = Some(
            parser
                .ks_parse_syntax(ctx.interner_mut())
                .map_err(|e| e.to_string())?,
        );
        Ok(())
    }

    pub fn scope(&mut self) -> Result<(), JsValue> {
        let ctx = self.context.as_ref().unwrap();
        let (ast, _) = self.syntax.as_mut().unwrap();
        ast.analyze_scope(ctx.realm().scope(), ctx.interner())
            .map_err(JsValue::from_str)
    }

    pub fn parse(&mut self) -> Result<(), JsValue> {
        let ctx = self.context.as_mut().unwrap();
        self.script = Some(
            Script::parse(Source::from_bytes(&self.source), None, ctx)
                .map_err(|e| e.to_string())?,
        );
        Ok(())
    }

    pub fn compile(&mut self) -> Result<(), JsValue> {
        let ctx = self.context.as_mut().unwrap();
        self.script
            .as_ref()
            .unwrap()
            .codeblock(ctx)
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn prepare_pack(&mut self) -> Result<(), JsValue> {
        let ctx = self.context.as_mut().unwrap();
        self.inputs = self
            .script
            .as_ref()
            .unwrap()
            .ks_pack_inputs(ctx)
            .map_err(|e| e.to_string())?;
        self.packed.reserve(self.inputs.len());
        Ok(())
    }

    pub fn pack(&mut self) -> usize {
        self.packed
            .extend(self.inputs.iter().map(|b| Script::ks_pack(b)));
        self.packed.len()
    }

    pub fn execute(&mut self) -> Result<(), JsValue> {
        let ctx = self.context.as_mut().unwrap();
        let value = self
            .script
            .as_ref()
            .unwrap()
            .evaluate(ctx)
            .map_err(|e| e.to_string())?;
        self.value = Some(value);
        Ok(())
    }

    pub fn result(&self) -> String {
        self.value.as_ref().unwrap().display().to_string()
    }
}

#[wasm_bindgen]
pub fn ks_boa_collect() {
    gc::force_collect();
}
