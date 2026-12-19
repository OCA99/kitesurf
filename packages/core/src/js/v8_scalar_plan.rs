// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Compiles a strictly bounded V8 function subset into a pure-data scalar plan.
//! Plans hold no GC roots, use the Boa host trait seam for `this` and proxies,
//! and reject any free identifier or unsupported syntax before execution.

use boa_engine::{
    object::JsObject, property::PropertyKey, value::Numeric, Context, JsBigInt, JsError, JsString,
    JsValue as BoaValue,
};

const MAX_SRC_LEN: usize = 512;
const MAX_STMTS: usize = 12;
const MAX_LOCALS: usize = 8;
const MAX_PARAMS: usize = 5;
const MAX_OPS: usize = 48;
const MAX_REGS: usize = 16;
const MAX_THIS_PROPS: usize = 4;
const MAX_OBJ_PROPS: usize = 8;
const MAX_STR_LITS: usize = 16;
const MAX_NUM_LITS: usize = 32;
const MAX_CALL_ARGS: usize = 3;
const MAX_EXPR_DEPTH: u32 = 32;

const ALL_REGS_FREE: u16 = u16::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum V8UnaryOp {
    Plus,
    Neg,
    BitNot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum V8BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    Ushr,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum V8PlanOp {
    LoadNum {
        dst: u8,
        lit: u8,
    },
    LoadStr {
        dst: u8,
        lit: u8,
    },
    LoadBool {
        dst: u8,
        val: bool,
    },
    LoadNull {
        dst: u8,
    },
    LoadArg {
        dst: u8,
        arg: u8,
    },
    LoadReg {
        dst: u8,
        src: u8,
    },
    LoadThisProp {
        dst: u8,
        prop: u8,
    },
    LoadObjProp {
        dst: u8,
        src: u8,
        prop: u8,
    },
    LoadLength {
        dst: u8,
        src: u8,
    },
    StrSlice1 {
        dst: u8,
        str_reg: u8,
        arg_reg: u8,
    },
    CallParam {
        fn_arg_idx: u8,
        args: [u8; MAX_CALL_ARGS],
        argc: u8,
        dst: u8,
    },
    Unary {
        dst: u8,
        op: V8UnaryOp,
        src: u8,
    },
    Binary {
        dst: u8,
        op: V8BinaryOp,
        lhs: u8,
        rhs: u8,
    },
    Concat {
        dst: u8,
        lhs: u8,
        rhs: u8,
    },
    SetThisProp {
        prop: u8,
        src: u8,
    },
    Return {
        src: u8,
    },
    ReturnUndefined,
}

#[derive(Debug, Clone)]
pub(crate) struct V8ScalarPlan {
    pub(crate) param_count: u8,
    pub(crate) reg_count: u8,
    pub(crate) uses_this: bool,
    pub(crate) has_this_write: bool,
    pub(crate) uses_str_slice: bool,
    pub(crate) has_call_param: bool,
    pub(crate) this_props: Vec<Box<str>>,
    pub(crate) obj_props: Vec<Box<str>>,
    pub(crate) str_lits: Vec<Box<str>>,
    pub(crate) num_lits: Vec<f64>,
    pub(crate) ops: Vec<V8PlanOp>,
}

#[derive(Debug)]
#[allow(dead_code)]
pub(crate) enum V8PlanExec {
    Value(BoaValue),
    Throw(JsError),
    Bail,
}

pub(crate) trait V8PlanHost {
    fn read_this_prop(&mut self, prop_idx: usize, prop_name: &str) -> Option<BoaValue>;
    fn can_write_this_prop(&mut self, prop_idx: usize, prop_name: &str) -> bool;
    fn write_this_prop(&mut self, prop_idx: usize, prop_name: &str, val: BoaValue) -> bool;
    fn is_host_proxy(&self, obj: &JsObject) -> bool;
    fn str_slice_pristine(&self) -> bool;
}

#[allow(dead_code)]
pub(crate) fn compile_v8_scalar_plan(src: &str) -> Option<V8ScalarPlan> {
    if src.len() > MAX_SRC_LEN {
        return None;
    }
    let mut compiler = Compiler::new(src);
    compiler.parse_header()?;
    let plan = compiler.into_plan()?;
    if !verify_plan(&plan) {
        return None;
    }
    Some(plan)
}

#[allow(dead_code)]
pub(crate) fn exec_v8_scalar_plan<H: V8PlanHost>(
    plan: &V8ScalarPlan,
    args: &[BoaValue],
    host: &mut H,
    ctx: &mut Context,
) -> V8PlanExec {
    match exec_plan_inner(plan, args, host, ctx) {
        Ok(value) => V8PlanExec::Value(value),
        Err(outcome) => outcome,
    }
}

fn exec_plan_inner<H: V8PlanHost>(
    plan: &V8ScalarPlan,
    args: &[BoaValue],
    host: &mut H,
    ctx: &mut Context,
) -> Result<BoaValue, V8PlanExec> {
    let mut regs: [BoaValue; MAX_REGS] = std::array::from_fn(|_| BoaValue::undefined());
    let mut staged: [Option<BoaValue>; MAX_THIS_PROPS] = std::array::from_fn(|_| None);
    let mut side_effect_ran = false;
    for op in &plan.ops {
        match *op {
            V8PlanOp::LoadNum { dst, lit } => {
                regs[dst as usize] = BoaValue::from(plan.num_lits[lit as usize]);
            }
            V8PlanOp::LoadStr { dst, lit } => {
                let string = JsString::from(plan.str_lits[lit as usize].as_ref());
                regs[dst as usize] = BoaValue::from(string);
            }
            V8PlanOp::LoadBool { dst, val } => {
                regs[dst as usize] = BoaValue::from(val);
            }
            V8PlanOp::LoadNull { dst } => {
                regs[dst as usize] = BoaValue::null();
            }
            V8PlanOp::LoadArg { dst, arg } => {
                let value = args
                    .get(arg as usize)
                    .cloned()
                    .unwrap_or_else(BoaValue::undefined);
                regs[dst as usize] = value;
            }
            V8PlanOp::LoadReg { dst, src } => {
                regs[dst as usize] = regs[src as usize].clone();
            }
            V8PlanOp::LoadThisProp { dst, prop } => {
                let idx = prop as usize;
                let value = if let Some(staged_value) = staged[idx].as_ref() {
                    staged_value.clone()
                } else {
                    match host.read_this_prop(idx, plan.this_props[idx].as_ref()) {
                        Some(value) => value,
                        None => return Err(V8PlanExec::Bail),
                    }
                };
                regs[dst as usize] = value;
            }
            V8PlanOp::SetThisProp { prop, src } => {
                let idx = prop as usize;
                let value = regs[src as usize].clone();
                if !is_plan_primitive(&value) {
                    return Err(V8PlanExec::Bail);
                }
                if !host.can_write_this_prop(idx, plan.this_props[idx].as_ref()) {
                    return Err(V8PlanExec::Bail);
                }
                staged[idx] = Some(value);
            }
            V8PlanOp::LoadObjProp { dst, src, prop } => {
                let Some(obj) = regs[src as usize].as_object() else {
                    return Err(V8PlanExec::Bail);
                };
                if !obj.is_ordinary() || host.is_host_proxy(&obj) {
                    return Err(V8PlanExec::Bail);
                }
                let key = PropertyKey::from(JsString::from(plan.obj_props[prop as usize].as_ref()));
                let value = {
                    let Ok(borrowed) = obj.try_borrow() else {
                        return Err(V8PlanExec::Bail);
                    };
                    let descriptor = borrowed.properties().get(&key);
                    let value = match descriptor {
                        Some(descriptor) if descriptor.is_data_descriptor() => {
                            descriptor.value().cloned()
                        }
                        _ => None,
                    };
                    drop(borrowed);
                    value
                };
                let Some(value) = value else {
                    return Err(V8PlanExec::Bail);
                };
                regs[dst as usize] = value;
            }
            V8PlanOp::LoadLength { dst, src } => {
                let Some(string) = regs[src as usize].as_string() else {
                    return Err(V8PlanExec::Bail);
                };
                let Ok(length) = i32::try_from(string.len()) else {
                    return Err(V8PlanExec::Bail);
                };
                regs[dst as usize] = BoaValue::from(length);
            }
            V8PlanOp::StrSlice1 {
                dst,
                str_reg,
                arg_reg,
            } => {
                let value = exec_str_slice(&regs[str_reg as usize], &regs[arg_reg as usize], host)?;
                regs[dst as usize] = value;
            }
            V8PlanOp::CallParam {
                fn_arg_idx,
                args: arg_regs,
                argc,
                dst,
            } => {
                let callee_value = match args.get(fn_arg_idx as usize) {
                    Some(value) => value,
                    None => return Err(V8PlanExec::Bail),
                };
                let Some(callee) = callee_value.as_object() else {
                    return Err(V8PlanExec::Bail);
                };
                if !callee.is_callable() || host.is_host_proxy(&callee) {
                    return Err(V8PlanExec::Bail);
                }
                let mut call_args = [
                    BoaValue::undefined(),
                    BoaValue::undefined(),
                    BoaValue::undefined(),
                ];
                for i in 0..argc as usize {
                    call_args[i] = regs[arg_regs[i] as usize].clone();
                }
                match callee.call(&BoaValue::undefined(), &call_args[..argc as usize], ctx) {
                    Ok(value) => {
                        regs[dst as usize] = value;
                        side_effect_ran = true;
                    }
                    Err(error) => return Err(V8PlanExec::Throw(error)),
                }
            }
            V8PlanOp::Unary { dst, op, src } => {
                let value = regs[src as usize].clone();
                let result = exec_unary(op, &value, ctx, side_effect_ran)?;
                regs[dst as usize] = result;
            }
            V8PlanOp::Binary { dst, op, lhs, rhs } => {
                let left = regs[lhs as usize].clone();
                let right = regs[rhs as usize].clone();
                let result = exec_binary(op, &left, &right, ctx, side_effect_ran)?;
                regs[dst as usize] = result;
            }
            V8PlanOp::Concat { dst, lhs, rhs } => {
                let left = regs[lhs as usize].clone();
                let right = regs[rhs as usize].clone();
                let result = exec_concat(&left, &right, ctx, side_effect_ran)?;
                regs[dst as usize] = result;
            }
            V8PlanOp::Return { src } => {
                let value = regs[src as usize].clone();
                commit_staged_writes(plan, &mut staged, host)?;
                return Ok(value);
            }
            V8PlanOp::ReturnUndefined => {
                commit_staged_writes(plan, &mut staged, host)?;
                return Ok(BoaValue::undefined());
            }
        }
    }
    Err(V8PlanExec::Bail)
}

fn is_plan_primitive(value: &BoaValue) -> bool {
    value.is_null()
        || value.is_undefined()
        || value.is_boolean()
        || value.is_number()
        || value.is_string()
}

fn commit_staged_writes<H: V8PlanHost>(
    plan: &V8ScalarPlan,
    staged: &mut [Option<BoaValue>; MAX_THIS_PROPS],
    host: &mut H,
) -> Result<(), V8PlanExec> {
    for idx in 0..MAX_THIS_PROPS {
        if staged[idx].is_some() && !host.can_write_this_prop(idx, plan.this_props[idx].as_ref()) {
            return Err(V8PlanExec::Bail);
        }
    }
    for idx in 0..MAX_THIS_PROPS {
        let Some(value) = staged[idx].take() else {
            continue;
        };
        if !host.write_this_prop(idx, plan.this_props[idx].as_ref(), value) {
            return Err(V8PlanExec::Bail);
        }
    }
    Ok(())
}

fn exec_unary(
    op: V8UnaryOp,
    value: &BoaValue,
    ctx: &mut Context,
    side_effect_ran: bool,
) -> Result<BoaValue, V8PlanExec> {
    if !side_effect_ran && !is_plan_primitive(value) {
        return Err(V8PlanExec::Bail);
    }
    match op {
        V8UnaryOp::Plus => {
            let number = value.to_number(ctx).map_err(V8PlanExec::Throw)?;
            Ok(BoaValue::from(number))
        }
        V8UnaryOp::Neg => value.neg(ctx).map_err(V8PlanExec::Throw),
        V8UnaryOp::BitNot => {
            let numeric = value.to_numeric(ctx).map_err(V8PlanExec::Throw)?;
            match numeric {
                Numeric::Number(number) => {
                    let int = BoaValue::from(number)
                        .to_i32(ctx)
                        .map_err(V8PlanExec::Throw)?;
                    Ok(BoaValue::from(!int))
                }
                Numeric::BigInt(bigint) => Ok(BoaValue::from(JsBigInt::not(&bigint))),
            }
        }
    }
}

fn exec_binary(
    op: V8BinaryOp,
    left: &BoaValue,
    right: &BoaValue,
    ctx: &mut Context,
    side_effect_ran: bool,
) -> Result<BoaValue, V8PlanExec> {
    if !side_effect_ran && (!is_plan_primitive(left) || !is_plan_primitive(right)) {
        return Err(V8PlanExec::Bail);
    }
    match op {
        V8BinaryOp::Add => left.add(right, ctx),
        V8BinaryOp::Sub => left.sub(right, ctx),
        V8BinaryOp::Mul => left.mul(right, ctx),
        V8BinaryOp::Div => left.div(right, ctx),
        V8BinaryOp::Rem => left.rem(right, ctx),
        V8BinaryOp::BitAnd => left.bitand(right, ctx),
        V8BinaryOp::BitOr => left.bitor(right, ctx),
        V8BinaryOp::BitXor => left.bitxor(right, ctx),
        V8BinaryOp::Shl => left.shl(right, ctx),
        V8BinaryOp::Shr => left.shr(right, ctx),
        V8BinaryOp::Ushr => left.ushr(right, ctx),
    }
    .map_err(V8PlanExec::Throw)
}

fn exec_concat(
    left: &BoaValue,
    right: &BoaValue,
    ctx: &mut Context,
    side_effect_ran: bool,
) -> Result<BoaValue, V8PlanExec> {
    let left = template_to_string(left, ctx, side_effect_ran)?;
    let right = template_to_string(right, ctx, side_effect_ran)?;
    let joined = JsString::concat(left.as_str(), right.as_str());
    Ok(BoaValue::from(joined))
}

fn template_to_string(
    value: &BoaValue,
    ctx: &mut Context,
    side_effect_ran: bool,
) -> Result<JsString, V8PlanExec> {
    if !side_effect_ran && !is_plan_primitive(value) {
        return Err(V8PlanExec::Bail);
    }
    value.to_string(ctx).map_err(V8PlanExec::Throw)
}

fn exec_str_slice<H: V8PlanHost>(
    string_value: &BoaValue,
    start_value: &BoaValue,
    host: &mut H,
) -> Result<BoaValue, V8PlanExec> {
    if !host.str_slice_pristine() {
        return Err(V8PlanExec::Bail);
    }
    let Some(string) = string_value.as_string() else {
        return Err(V8PlanExec::Bail);
    };
    let Some(start) = start_value.as_number() else {
        return Err(V8PlanExec::Bail);
    };
    let length = string.len();
    let int_start = if start.is_nan() {
        0.0
    } else if start.is_infinite() {
        start
    } else {
        start.trunc()
    };
    let from = if int_start == f64::NEG_INFINITY {
        0
    } else if int_start < 0.0 {
        let shifted = length as f64 + int_start;
        if shifted <= 0.0 {
            0
        } else if shifted >= length as f64 {
            length
        } else {
            shifted as usize
        }
    } else if int_start >= length as f64 {
        length
    } else {
        int_start as usize
    };
    let Some(sliced) = string.get(from..length) else {
        return Err(V8PlanExec::Bail);
    };
    Ok(BoaValue::from(sliced))
}

fn verify_plan(plan: &V8ScalarPlan) -> bool {
    if plan.param_count as usize > MAX_PARAMS
        || plan.reg_count as usize > MAX_REGS
        || plan.ops.is_empty()
        || plan.ops.len() > MAX_OPS
        || plan.this_props.len() > MAX_THIS_PROPS
        || plan.obj_props.len() > MAX_OBJ_PROPS
        || plan.str_lits.len() > MAX_STR_LITS
        || plan.num_lits.len() > MAX_NUM_LITS
    {
        return false;
    }
    let regs = plan.reg_count;
    let mut seen_call = false;
    let mut seen_return = false;
    let mut seen_this = false;
    let mut seen_set_this = false;
    for op in &plan.ops {
        if seen_return {
            return false;
        }
        match *op {
            V8PlanOp::LoadNum { dst, lit } => {
                if dst >= regs || usize::from(lit) >= plan.num_lits.len() {
                    return false;
                }
            }
            V8PlanOp::LoadStr { dst, lit } => {
                if dst >= regs || usize::from(lit) >= plan.str_lits.len() {
                    return false;
                }
            }
            V8PlanOp::LoadBool { dst, .. } | V8PlanOp::LoadNull { dst } => {
                if dst >= regs {
                    return false;
                }
            }
            V8PlanOp::LoadArg { dst, arg } => {
                if dst >= regs || arg >= plan.param_count {
                    return false;
                }
            }
            V8PlanOp::LoadReg { dst, src } => {
                if dst >= regs || src >= regs {
                    return false;
                }
            }
            V8PlanOp::LoadThisProp { dst, prop } => {
                if seen_call || dst >= regs || usize::from(prop) >= plan.this_props.len() {
                    return false;
                }
                seen_this = true;
            }
            V8PlanOp::LoadObjProp { dst, src, prop } => {
                if seen_call
                    || dst >= regs
                    || src >= regs
                    || usize::from(prop) >= plan.obj_props.len()
                {
                    return false;
                }
            }
            V8PlanOp::LoadLength { dst, src } => {
                if seen_call || dst >= regs || src >= regs {
                    return false;
                }
            }
            V8PlanOp::StrSlice1 {
                dst,
                str_reg,
                arg_reg,
            } => {
                if seen_call
                    || !plan.uses_str_slice
                    || dst >= regs
                    || str_reg >= regs
                    || arg_reg >= regs
                {
                    return false;
                }
            }
            V8PlanOp::CallParam {
                fn_arg_idx,
                args,
                argc,
                dst,
            } => {
                if seen_call
                    || !plan.has_call_param
                    || plan.has_this_write
                    || fn_arg_idx >= plan.param_count
                    || dst >= regs
                    || argc as usize > MAX_CALL_ARGS
                {
                    return false;
                }
                for &reg in &args[..argc as usize] {
                    if reg >= regs {
                        return false;
                    }
                }
                seen_call = true;
            }
            V8PlanOp::Unary { dst, src, .. } => {
                if dst >= regs || src >= regs {
                    return false;
                }
            }
            V8PlanOp::Binary { dst, lhs, rhs, .. } => {
                if dst >= regs || lhs >= regs || rhs >= regs {
                    return false;
                }
            }
            V8PlanOp::Concat { dst, lhs, rhs } => {
                if dst >= regs || lhs >= regs || rhs >= regs {
                    return false;
                }
            }
            V8PlanOp::SetThisProp { prop, src } => {
                if seen_call
                    || !plan.has_this_write
                    || usize::from(prop) >= plan.this_props.len()
                    || src >= regs
                {
                    return false;
                }
                seen_this = true;
                seen_set_this = true;
            }
            V8PlanOp::Return { src } => {
                if src >= regs {
                    return false;
                }
                seen_return = true;
            }
            V8PlanOp::ReturnUndefined => {
                seen_return = true;
            }
        }
    }
    if !seen_return || plan.uses_this != seen_this {
        return false;
    }
    if plan.has_call_param != seen_call || plan.has_this_write != seen_set_this {
        return false;
    }
    true
}

struct RegAlloc {
    free: u16,
    pinned: u16,
    max_used: u8,
}

impl RegAlloc {
    fn new() -> Self {
        Self {
            free: ALL_REGS_FREE,
            pinned: 0,
            max_used: 0,
        }
    }

    fn alloc(&mut self) -> Option<u8> {
        if self.free == 0 {
            return None;
        }
        let reg = self.free.trailing_zeros() as u8;
        self.free &= !(1u16 << reg);
        if reg + 1 > self.max_used {
            self.max_used = reg + 1;
        }
        Some(reg)
    }

    fn release(&mut self, reg: u8) {
        if (reg as usize) < MAX_REGS && (self.pinned & (1u16 << reg)) == 0 {
            self.free |= 1u16 << reg;
        }
    }

    fn pin(&mut self, reg: u8) {
        self.pinned |= 1u16 << reg;
    }

    fn reg_count(&self) -> u8 {
        self.max_used
    }
}

struct Compiler<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    is_arrow: bool,
    params: Vec<&'a str>,
    locals: Vec<(&'a str, u8)>,
    this_props: Vec<Box<str>>,
    obj_props: Vec<Box<str>>,
    str_lits: Vec<Box<str>>,
    num_lits: Vec<f64>,
    ops: Vec<V8PlanOp>,
    regs: RegAlloc,
    stmt_count: usize,
    uses_this: bool,
    has_this_write: bool,
    uses_str_slice: bool,
    has_call_param: bool,
    returned: bool,
    depth: u32,
}

impl<'a> Compiler<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            is_arrow: false,
            params: Vec::new(),
            locals: Vec::new(),
            this_props: Vec::new(),
            obj_props: Vec::new(),
            str_lits: Vec::new(),
            num_lits: Vec::new(),
            ops: Vec::new(),
            regs: RegAlloc::new(),
            stmt_count: 0,
            uses_this: false,
            has_this_write: false,
            uses_str_slice: false,
            has_call_param: false,
            returned: false,
            depth: 0,
        }
    }

    fn into_plan(self) -> Option<V8ScalarPlan> {
        let param_count = u8::try_from(self.params.len()).ok()?;
        Some(V8ScalarPlan {
            param_count,
            reg_count: self.regs.reg_count(),
            uses_this: self.uses_this,
            has_this_write: self.has_this_write,
            uses_str_slice: self.uses_str_slice,
            has_call_param: self.has_call_param,
            this_props: self.this_props,
            obj_props: self.obj_props,
            str_lits: self.str_lits,
            num_lits: self.num_lits,
            ops: self.ops,
        })
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(byte) = self.peek() {
            if matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0c) {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn starts_with(&self, text: &str) -> bool {
        self.src[self.pos..].starts_with(text)
    }

    fn starts_keyword(&self, keyword: &str) -> bool {
        let Some(rest) = self.src[self.pos..].strip_prefix(keyword) else {
            return false;
        };
        !matches!(rest.as_bytes().first(), Some(&byte) if is_ident_continue(byte))
    }

    fn expect_punct(&mut self, byte: u8) -> Option<()> {
        self.skip_ws();
        if self.peek() == Some(byte) {
            self.pos += 1;
            Some(())
        } else {
            None
        }
    }

    fn finish_eof(&mut self) -> Option<()> {
        self.skip_ws();
        if self.pos == self.bytes.len() {
            Some(())
        } else {
            None
        }
    }

    fn read_ident_raw(&mut self) -> Option<&'a str> {
        let first = self.peek()?;
        if !is_ident_start(first) {
            return None;
        }
        let start = self.pos;
        self.pos += 1;
        while let Some(byte) = self.peek() {
            if is_ident_continue(byte) {
                self.pos += 1;
            } else {
                break;
            }
        }
        Some(&self.src[start..self.pos])
    }

    fn emit(&mut self, op: V8PlanOp) -> Option<()> {
        if self.ops.len() >= MAX_OPS {
            return None;
        }
        self.ops.push(op);
        Some(())
    }

    fn alloc_reg(&mut self) -> Option<u8> {
        self.regs.alloc()
    }

    fn release_reg(&mut self, reg: u8) {
        self.regs.release(reg);
    }

    fn add_str_lit(&mut self, text: &str) -> Option<u8> {
        if let Some(index) = self
            .str_lits
            .iter()
            .position(|literal| literal.as_ref() == text)
        {
            return u8::try_from(index).ok();
        }
        if self.str_lits.len() >= MAX_STR_LITS {
            return None;
        }
        let index = u8::try_from(self.str_lits.len()).ok()?;
        self.str_lits.push(Box::from(text));
        Some(index)
    }

    fn add_num_lit(&mut self, value: f64) -> Option<u8> {
        let bits = value.to_bits();
        if let Some(index) = self
            .num_lits
            .iter()
            .position(|literal| literal.to_bits() == bits)
        {
            return u8::try_from(index).ok();
        }
        if self.num_lits.len() >= MAX_NUM_LITS {
            return None;
        }
        let index = u8::try_from(self.num_lits.len()).ok()?;
        self.num_lits.push(value);
        Some(index)
    }

    fn intern_this_prop(&mut self, name: &str) -> Option<u8> {
        if let Some(index) = self
            .this_props
            .iter()
            .position(|prop| prop.as_ref() == name)
        {
            return u8::try_from(index).ok();
        }
        if self.this_props.len() >= MAX_THIS_PROPS {
            return None;
        }
        let index = u8::try_from(self.this_props.len()).ok()?;
        self.this_props.push(Box::from(name));
        Some(index)
    }

    fn intern_obj_prop(&mut self, name: &str) -> Option<u8> {
        if let Some(index) = self.obj_props.iter().position(|prop| prop.as_ref() == name) {
            return u8::try_from(index).ok();
        }
        if self.obj_props.len() >= MAX_OBJ_PROPS {
            return None;
        }
        let index = u8::try_from(self.obj_props.len()).ok()?;
        self.obj_props.push(Box::from(name));
        Some(index)
    }

    fn parse_header(&mut self) -> Option<()> {
        self.skip_ws();
        if self.pos >= self.bytes.len() {
            return None;
        }
        if self.starts_keyword("function") {
            self.pos += "function".len();
            self.skip_ws();
            if self.peek() == Some(b'*') {
                return None;
            }
            if self.peek().is_some_and(is_ident_start) {
                let name = self.read_ident_raw()?;
                if !is_valid_binding_ident(name) {
                    return None;
                }
                self.skip_ws();
            }
            self.parse_param_parens()?;
            self.skip_ws();
            self.expect_punct(b'{')?;
            self.parse_block_body()?;
            self.finish_eof()
        } else if self.peek() == Some(b'(') {
            self.is_arrow = true;
            self.parse_param_parens()?;
            self.parse_arrow_tail()?;
            self.finish_eof()
        } else if self.peek().is_some_and(is_ident_start) {
            let first = self.read_ident_raw()?;
            if first == "async" || first == "class" {
                return None;
            }
            self.skip_ws();
            if self.starts_with("=>") {
                self.is_arrow = true;
                if !is_valid_binding_ident(first) {
                    return None;
                }
                self.params.push(first);
                self.parse_arrow_tail()?;
                self.finish_eof()
            } else if self.peek() == Some(b'(') {
                self.parse_param_parens()?;
                self.skip_ws();
                self.expect_punct(b'{')?;
                self.parse_block_body()?;
                self.finish_eof()
            } else if (first == "get" || first == "set") && self.peek().is_some_and(is_ident_start)
            {
                let prop = self.read_ident_raw()?;
                if prop == "__proto__" {
                    return None;
                }
                self.skip_ws();
                self.parse_param_parens()?;
                if first == "get" {
                    if !self.params.is_empty() {
                        return None;
                    }
                } else if self.params.len() != 1 {
                    return None;
                }
                self.skip_ws();
                self.expect_punct(b'{')?;
                self.parse_block_body()?;
                self.finish_eof()
            } else {
                None
            }
        } else {
            None
        }
    }

    fn parse_param_parens(&mut self) -> Option<()> {
        self.expect_punct(b'(')?;
        loop {
            self.skip_ws();
            if self.peek() == Some(b')') {
                self.pos += 1;
                return Some(());
            }
            if self.params.len() >= MAX_PARAMS {
                return None;
            }
            if self.starts_with("...") || self.peek() == Some(b'{') || self.peek() == Some(b'[') {
                return None;
            }
            let name = self.read_ident_raw()?;
            if !is_valid_binding_ident(name) {
                return None;
            }
            if self.params.iter().any(|&param| param == name) {
                return None;
            }
            self.params.push(name);
            self.skip_ws();
            if self.peek() == Some(b'=') {
                return None;
            }
            if self.peek() == Some(b',') {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b')') {
                    return None;
                }
                continue;
            }
            if self.peek() == Some(b')') {
                self.pos += 1;
                return Some(());
            }
            return None;
        }
    }

    fn parse_arrow_tail(&mut self) -> Option<()> {
        self.skip_ws();
        if !self.starts_with("=>") {
            return None;
        }
        self.pos += 2;
        self.skip_ws();
        if self.peek() == Some(b'{') {
            self.pos += 1;
            self.parse_block_body()
        } else {
            let src = self.parse_expr()?;
            self.emit(V8PlanOp::Return { src })?;
            self.returned = true;
            Some(())
        }
    }

    fn parse_block_body(&mut self) -> Option<()> {
        loop {
            self.skip_ws();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                break;
            }
            if self.returned || self.stmt_count >= MAX_STMTS {
                return None;
            }
            self.stmt_count += 1;
            self.parse_statement()?;
        }
        if !self.returned {
            self.emit(V8PlanOp::ReturnUndefined)?;
            self.returned = true;
        }
        Some(())
    }

    fn parse_statement(&mut self) -> Option<()> {
        self.skip_ws();
        if !self.peek().is_some_and(is_ident_start) {
            return None;
        }
        let token = self.read_ident_raw()?;
        match token {
            "const" | "let" => self.parse_var_decl(),
            "return" => self.parse_return_stmt(),
            "this" => self.parse_this_write(),
            _ => None,
        }
    }

    fn parse_var_decl(&mut self) -> Option<()> {
        self.skip_ws();
        let name = self.read_ident_raw()?;
        if !is_valid_binding_ident(name) {
            return None;
        }
        if self.params.iter().any(|&param| param == name)
            || self.locals.iter().any(|(local, _)| *local == name)
        {
            return None;
        }
        if self.locals.len() >= MAX_LOCALS {
            return None;
        }
        self.skip_ws();
        if self.peek() != Some(b'=') || matches!(self.peek_at(1), Some(b'=' | b'>')) {
            return None;
        }
        self.pos += 1;
        let reg = self.parse_expr()?;
        self.skip_ws();
        if self.peek() != Some(b';') {
            return None;
        }
        self.pos += 1;
        self.regs.pin(reg);
        self.locals.push((name, reg));
        Some(())
    }

    fn parse_return_stmt(&mut self) -> Option<()> {
        let mut has_newline = false;
        while let Some(byte) = self.peek() {
            if matches!(byte, b' ' | b'\t' | 0x0c) {
                self.pos += 1;
            } else if byte == b'\n' || byte == b'\r' {
                has_newline = true;
                self.pos += 1;
            } else {
                break;
            }
        }
        if has_newline {
            if self.peek() == Some(b';') {
                self.pos += 1;
                self.skip_ws();
            }
            if self.peek() != Some(b'}') {
                return None;
            }
            self.emit(V8PlanOp::ReturnUndefined)?;
            self.returned = true;
            return Some(());
        }
        if self.peek() == Some(b';') {
            self.pos += 1;
            self.skip_ws();
            if self.peek() != Some(b'}') {
                return None;
            }
            self.emit(V8PlanOp::ReturnUndefined)?;
            self.returned = true;
            return Some(());
        }
        if self.peek() == Some(b'}') {
            self.emit(V8PlanOp::ReturnUndefined)?;
            self.returned = true;
            return Some(());
        }
        if self.peek().is_none() {
            return None;
        }
        let src = self.parse_expr()?;
        self.skip_ws();
        match self.peek() {
            Some(b';') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() != Some(b'}') {
                    return None;
                }
            }
            Some(b'}') => {}
            _ => return None,
        }
        self.emit(V8PlanOp::Return { src })?;
        self.returned = true;
        Some(())
    }

    fn parse_this_write(&mut self) -> Option<()> {
        if self.is_arrow {
            return None;
        }
        self.uses_this = true;
        self.skip_ws();
        if self.peek() != Some(b'.') {
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        let prop = self.read_ident_raw()?;
        if prop == "__proto__" {
            return None;
        }
        self.skip_ws();
        if self.peek() != Some(b'=') || matches!(self.peek_at(1), Some(b'=' | b'>')) {
            return None;
        }
        self.pos += 1;
        let src = self.parse_expr()?;
        self.skip_ws();
        if self.peek() != Some(b';') {
            return None;
        }
        self.pos += 1;
        let prop_idx = self.intern_this_prop(prop)?;
        self.emit(V8PlanOp::SetThisProp {
            prop: prop_idx,
            src,
        })?;
        self.release_reg(src);
        self.has_this_write = true;
        Some(())
    }

    fn parse_expr(&mut self) -> Option<u8> {
        self.parse_binary(0)
    }

    fn parse_binary(&mut self, min_prec: u8) -> Option<u8> {
        let lhs = self.parse_unary()?;
        loop {
            let save = self.pos;
            self.skip_ws();
            let Some((op, prec, len)) = self.peek_binary_op() else {
                self.pos = save;
                break;
            };
            if prec < min_prec {
                self.pos = save;
                break;
            }
            self.pos += len;
            let rhs = self.parse_binary(prec + 1)?;
            self.emit(V8PlanOp::Binary {
                dst: lhs,
                op,
                lhs,
                rhs,
            })?;
            self.release_reg(rhs);
        }
        Some(lhs)
    }

    fn peek_binary_op(&self) -> Option<(V8BinaryOp, u8, usize)> {
        let rest = &self.src[self.pos..];
        if rest.starts_with(">>>") {
            return Some((V8BinaryOp::Ushr, 3, 3));
        }
        if rest.starts_with(">>") {
            return Some((V8BinaryOp::Shr, 3, 2));
        }
        if rest.starts_with("<<") {
            return Some((V8BinaryOp::Shl, 3, 2));
        }
        let byte = self.peek()?;
        match byte {
            b'|' => {
                if rest.starts_with("||") {
                    None
                } else {
                    Some((V8BinaryOp::BitOr, 0, 1))
                }
            }
            b'^' => Some((V8BinaryOp::BitXor, 1, 1)),
            b'&' => {
                if rest.starts_with("&&") {
                    None
                } else {
                    Some((V8BinaryOp::BitAnd, 2, 1))
                }
            }
            b'+' => Some((V8BinaryOp::Add, 4, 1)),
            b'-' => Some((V8BinaryOp::Sub, 4, 1)),
            b'*' => Some((V8BinaryOp::Mul, 5, 1)),
            b'/' => {
                if rest.starts_with("//") || rest.starts_with("/*") {
                    None
                } else {
                    Some((V8BinaryOp::Div, 5, 1))
                }
            }
            b'%' => Some((V8BinaryOp::Rem, 5, 1)),
            _ => None,
        }
    }

    fn parse_unary(&mut self) -> Option<u8> {
        self.skip_ws();
        let byte = self.peek()?;
        if matches!(byte, b'+' | b'-' | b'~') {
            if (byte == b'+' && self.peek_at(1) == Some(b'+'))
                || (byte == b'-' && self.peek_at(1) == Some(b'-'))
            {
                return None;
            }
            self.pos += 1;
            let src = self.parse_unary()?;
            let op = match byte {
                b'+' => V8UnaryOp::Plus,
                b'-' => V8UnaryOp::Neg,
                _ => V8UnaryOp::BitNot,
            };
            self.emit(V8PlanOp::Unary { dst: src, op, src })?;
            return Some(src);
        }
        self.parse_postfix()
    }

    fn parse_postfix(&mut self) -> Option<u8> {
        let (reg, mut simple_ident) = self.parse_primary()?;
        loop {
            let save = self.pos;
            self.skip_ws();
            if self.peek() != Some(b'.') {
                self.pos = save;
                break;
            }
            self.pos += 1;
            self.skip_ws();
            if self.peek() == Some(b'.') {
                return None;
            }
            let prop = self.read_ident_raw()?;
            self.skip_ws();
            if prop == "slice" && self.peek() == Some(b'(') {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b')') {
                    return None;
                }
                let arg = self.parse_expr()?;
                self.skip_ws();
                if self.peek() != Some(b')') {
                    return None;
                }
                self.pos += 1;
                self.emit(V8PlanOp::StrSlice1 {
                    dst: reg,
                    str_reg: reg,
                    arg_reg: arg,
                })?;
                self.release_reg(arg);
                self.uses_str_slice = true;
                simple_ident = false;
                continue;
            }
            if self.peek() == Some(b'(') {
                return None;
            }
            if prop == "length" {
                self.emit(V8PlanOp::LoadLength { dst: reg, src: reg })?;
                simple_ident = false;
                continue;
            }
            if prop == "__proto__" {
                return None;
            }
            if !simple_ident {
                return None;
            }
            let prop_idx = self.intern_obj_prop(prop)?;
            self.emit(V8PlanOp::LoadObjProp {
                dst: reg,
                src: reg,
                prop: prop_idx,
            })?;
            simple_ident = false;
        }
        Some(reg)
    }

    fn parse_primary(&mut self) -> Option<(u8, bool)> {
        self.depth += 1;
        if self.depth > MAX_EXPR_DEPTH {
            self.depth -= 1;
            return None;
        }
        let result = self.parse_primary_inner();
        self.depth -= 1;
        result
    }

    fn parse_primary_inner(&mut self) -> Option<(u8, bool)> {
        self.skip_ws();
        let byte = self.peek()?;
        match byte {
            b'(' => {
                self.pos += 1;
                let reg = self.parse_expr()?;
                self.skip_ws();
                if self.peek() != Some(b')') {
                    return None;
                }
                self.pos += 1;
                Some((reg, false))
            }
            b'"' | b'\'' => {
                let text = self.parse_quoted_string()?;
                let lit = self.add_str_lit(&text)?;
                let dst = self.alloc_reg()?;
                self.emit(V8PlanOp::LoadStr { dst, lit })?;
                Some((dst, false))
            }
            b'`' => {
                let reg = self.parse_template()?;
                Some((reg, false))
            }
            b'0'..=b'9' => {
                let value = self.parse_number()?;
                let lit = self.add_num_lit(value)?;
                let dst = self.alloc_reg()?;
                self.emit(V8PlanOp::LoadNum { dst, lit })?;
                Some((dst, false))
            }
            _ if is_ident_start(byte) => {
                let ident = self.read_ident_raw()?;
                match ident {
                    "true" => {
                        let dst = self.alloc_reg()?;
                        self.emit(V8PlanOp::LoadBool { dst, val: true })?;
                        Some((dst, false))
                    }
                    "false" => {
                        let dst = self.alloc_reg()?;
                        self.emit(V8PlanOp::LoadBool { dst, val: false })?;
                        Some((dst, false))
                    }
                    "null" => {
                        let dst = self.alloc_reg()?;
                        self.emit(V8PlanOp::LoadNull { dst })?;
                        Some((dst, false))
                    }
                    "this" => self.parse_this_read(),
                    _ => {
                        if let Some((_, local_reg)) =
                            self.locals.iter().find(|(name, _)| *name == ident)
                        {
                            let local_reg = *local_reg;
                            let dst = self.alloc_reg()?;
                            self.emit(V8PlanOp::LoadReg {
                                dst,
                                src: local_reg,
                            })?;
                            return Some((dst, true));
                        }
                        if let Some(param_idx) =
                            self.params.iter().position(|&param| param == ident)
                        {
                            let save = self.pos;
                            self.skip_ws();
                            if self.peek() == Some(b'(') {
                                return self.parse_call_param(param_idx as u8);
                            }
                            self.pos = save;
                            let dst = self.alloc_reg()?;
                            self.emit(V8PlanOp::LoadArg {
                                dst,
                                arg: param_idx as u8,
                            })?;
                            return Some((dst, true));
                        }
                        None
                    }
                }
            }
            _ => None,
        }
    }

    fn parse_this_read(&mut self) -> Option<(u8, bool)> {
        if self.is_arrow {
            return None;
        }
        self.uses_this = true;
        self.skip_ws();
        if self.peek() != Some(b'.') {
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        let prop = self.read_ident_raw()?;
        if prop == "__proto__" {
            return None;
        }
        let prop_idx = self.intern_this_prop(prop)?;
        let dst = self.alloc_reg()?;
        self.emit(V8PlanOp::LoadThisProp {
            dst,
            prop: prop_idx,
        })?;
        Some((dst, false))
    }

    fn parse_call_param(&mut self, fn_arg_idx: u8) -> Option<(u8, bool)> {
        if self.has_call_param {
            return None;
        }
        self.expect_punct(b'(')?;
        let mut arg_regs = [0u8; MAX_CALL_ARGS];
        let mut arena = [0u8; MAX_CALL_ARGS];
        let mut argc = 0usize;
        loop {
            self.skip_ws();
            if self.peek() == Some(b')') {
                self.pos += 1;
                break;
            }
            if argc >= MAX_CALL_ARGS {
                return None;
            }
            let reg = self.parse_expr()?;
            arena[argc] = reg;
            argc += 1;
            self.skip_ws();
            if self.peek() == Some(b',') {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b')') {
                    return None;
                }
                continue;
            }
            if self.peek() == Some(b')') {
                self.pos += 1;
                break;
            }
            return None;
        }
        self.has_call_param = true;
        let dst = if argc > 0 {
            let dst = arena[0];
            for i in 1..argc {
                self.release_reg(arena[i]);
            }
            dst
        } else {
            self.alloc_reg()?
        };
        for i in 0..argc {
            arg_regs[i] = arena[i];
        }
        self.emit(V8PlanOp::CallParam {
            fn_arg_idx,
            args: arg_regs,
            argc: argc as u8,
            dst,
        })?;
        Some((dst, false))
    }

    fn parse_quoted_string(&mut self) -> Option<String> {
        let quote = self.peek()?;
        self.pos += 1;
        let mut out = String::new();
        loop {
            let byte = self.peek()?;
            if byte == quote {
                self.pos += 1;
                return Some(out);
            }
            if byte == b'\\' {
                self.pos += 1;
                let escape = self.peek()?;
                self.pos += 1;
                match escape {
                    b'\\' => out.push('\\'),
                    b'\'' => out.push('\''),
                    b'"' => out.push('"'),
                    b'n' => out.push('\n'),
                    b't' => out.push('\t'),
                    b'r' => out.push('\r'),
                    _ => return None,
                }
                continue;
            }
            if byte == b'\n' || byte == b'\r' {
                return None;
            }
            let ch = self.src[self.pos..].chars().next()?;
            self.pos += ch.len_utf8();
            out.push(ch);
        }
    }

    fn parse_template(&mut self) -> Option<u8> {
        self.pos += 1;
        let mut current: Option<u8> = None;
        let mut chunk = String::new();
        loop {
            let byte = self.peek()?;
            if byte == b'`' {
                self.pos += 1;
                if !chunk.is_empty() || current.is_none() {
                    let lit = self.add_str_lit(&chunk)?;
                    let dst = self.alloc_reg()?;
                    self.emit(V8PlanOp::LoadStr { dst, lit })?;
                    match current {
                        Some(cur) => {
                            self.emit(V8PlanOp::Concat {
                                dst: cur,
                                lhs: cur,
                                rhs: dst,
                            })?;
                            self.release_reg(dst);
                        }
                        None => current = Some(dst),
                    }
                }
                return current;
            }
            if byte == b'\\' {
                self.pos += 1;
                let escape = self.peek()?;
                self.pos += 1;
                match escape {
                    b'\\' => chunk.push('\\'),
                    b'`' => chunk.push('`'),
                    b'$' => chunk.push('$'),
                    b'\'' => chunk.push('\''),
                    b'"' => chunk.push('"'),
                    b'n' => chunk.push('\n'),
                    b't' => chunk.push('\t'),
                    b'r' => chunk.push('\r'),
                    _ => return None,
                }
                continue;
            }
            if byte == b'$' && self.peek_at(1) == Some(b'{') {
                if !chunk.is_empty() {
                    let lit = self.add_str_lit(&chunk)?;
                    chunk.clear();
                    let lit_reg = self.alloc_reg()?;
                    self.emit(V8PlanOp::LoadStr { dst: lit_reg, lit })?;
                    match current {
                        Some(cur) => {
                            self.emit(V8PlanOp::Concat {
                                dst: cur,
                                lhs: cur,
                                rhs: lit_reg,
                            })?;
                            self.release_reg(lit_reg);
                        }
                        None => current = Some(lit_reg),
                    }
                }
                self.pos += 2;
                let expr_reg = self.parse_expr()?;
                self.skip_ws();
                if self.peek() != Some(b'}') {
                    return None;
                }
                self.pos += 1;
                match current {
                    Some(cur) => {
                        self.emit(V8PlanOp::Concat {
                            dst: cur,
                            lhs: cur,
                            rhs: expr_reg,
                        })?;
                        self.release_reg(expr_reg);
                    }
                    None => {
                        let empty_lit = self.add_str_lit("")?;
                        let empty_reg = self.alloc_reg()?;
                        self.emit(V8PlanOp::LoadStr {
                            dst: empty_reg,
                            lit: empty_lit,
                        })?;
                        self.emit(V8PlanOp::Concat {
                            dst: empty_reg,
                            lhs: empty_reg,
                            rhs: expr_reg,
                        })?;
                        self.release_reg(expr_reg);
                        current = Some(empty_reg);
                    }
                }
                continue;
            }
            if byte == b'\n' || byte == b'\r' {
                return None;
            }
            let ch = self.src[self.pos..].chars().next()?;
            self.pos += ch.len_utf8();
            chunk.push(ch);
        }
    }

    fn parse_number(&mut self) -> Option<f64> {
        let start = self.pos;
        if self.peek() == Some(b'0') && matches!(self.peek_at(1), Some(b'x' | b'X')) {
            self.pos += 2;
            let digits_start = self.pos;
            let mut value: u64 = 0;
            while let Some(byte) = self.peek() {
                let digit = match byte {
                    b'0'..=b'9' => byte - b'0',
                    b'a'..=b'f' => byte - b'a' + 10,
                    b'A'..=b'F' => byte - b'A' + 10,
                    _ => break,
                };
                value = value.checked_mul(16)?.checked_add(u64::from(digit))?;
                if value > (1u64 << 53) {
                    return None;
                }
                self.pos += 1;
            }
            if self.pos == digits_start || self.peek().is_some_and(is_ident_continue) {
                return None;
            }
            return Some(value as f64);
        }
        let digits_start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        if self.pos == digits_start {
            return None;
        }
        let int_len = self.pos - digits_start;
        if int_len > 1 && self.bytes[digits_start] == b'0' {
            return None;
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            let frac_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == frac_start {
                return None;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == exp_start {
                return None;
            }
        }
        if self.peek().is_some_and(is_ident_continue) {
            return None;
        }
        let text = &self.src[start..self.pos];
        text.parse::<f64>().ok()
    }
}

fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$'
}

fn is_ident_continue(byte: u8) -> bool {
    is_ident_start(byte) || byte.is_ascii_digit()
}

fn is_valid_binding_ident(name: &str) -> bool {
    !name.is_empty() && !is_reserved_binding(name)
}

fn is_reserved_binding(name: &str) -> bool {
    matches!(
        name,
        "break"
            | "case"
            | "catch"
            | "class"
            | "const"
            | "continue"
            | "debugger"
            | "default"
            | "delete"
            | "do"
            | "else"
            | "enum"
            | "export"
            | "extends"
            | "false"
            | "finally"
            | "for"
            | "function"
            | "if"
            | "import"
            | "in"
            | "instanceof"
            | "new"
            | "null"
            | "return"
            | "super"
            | "switch"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typeof"
            | "var"
            | "void"
            | "while"
            | "with"
            | "yield"
            | "let"
            | "await"
            | "static"
            | "implements"
            | "interface"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "eval"
            | "arguments"
            | "undefined"
            | "NaN"
            | "Infinity"
            | "async"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use boa_engine::Source;

    struct MockHost {
        props: Vec<(String, BoaValue)>,
        writable: Vec<(String, bool)>,
        host_proxies: Vec<JsObject>,
        pristine: bool,
        writes: Vec<(String, BoaValue)>,
        can_write_calls: usize,
    }

    impl MockHost {
        fn new(props: &[(&str, BoaValue)]) -> Self {
            Self {
                props: props
                    .iter()
                    .map(|(name, value)| ((*name).to_string(), value.clone()))
                    .collect(),
                writable: Vec::new(),
                host_proxies: Vec::new(),
                pristine: true,
                writes: Vec::new(),
                can_write_calls: 0,
            }
        }

        fn set_writable(mut self, name: &str, writable: bool) -> Self {
            self.writable.push((name.to_string(), writable));
            self
        }

        fn add_host_proxy(mut self, obj: JsObject) -> Self {
            self.host_proxies.push(obj);
            self
        }

        fn with_pristine(mut self, pristine: bool) -> Self {
            self.pristine = pristine;
            self
        }

        fn prop(&self, name: &str) -> Option<&BoaValue> {
            self.props
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value)
        }
    }

    impl V8PlanHost for MockHost {
        fn read_this_prop(&mut self, _prop_idx: usize, prop_name: &str) -> Option<BoaValue> {
            self.prop(prop_name).cloned()
        }

        fn can_write_this_prop(&mut self, _prop_idx: usize, prop_name: &str) -> bool {
            self.can_write_calls += 1;
            self.writable
                .iter()
                .find(|(name, _)| name == prop_name)
                .map(|(_, writable)| *writable)
                .unwrap_or(true)
        }

        fn write_this_prop(&mut self, _prop_idx: usize, prop_name: &str, val: BoaValue) -> bool {
            let writable = self
                .writable
                .iter()
                .find(|(name, _)| name == prop_name)
                .map(|(_, writable)| *writable)
                .unwrap_or(true);
            if !writable {
                return false;
            }
            match self.props.iter_mut().find(|(name, _)| name == prop_name) {
                Some((_, slot)) => *slot = val.clone(),
                None => self.props.push((prop_name.to_string(), val.clone())),
            }
            self.writes.push((prop_name.to_string(), val));
            true
        }

        fn is_host_proxy(&self, obj: &JsObject) -> bool {
            self.host_proxies
                .iter()
                .any(|proxy| JsObject::equals(proxy, obj))
        }

        fn str_slice_pristine(&self) -> bool {
            self.pristine
        }
    }

    fn compile(src: &str) -> V8ScalarPlan {
        compile_v8_scalar_plan(src).unwrap_or_else(|| panic!("expected plan for: {src}"))
    }

    fn exec_plan(
        plan: &V8ScalarPlan,
        args: &[BoaValue],
        host: &mut MockHost,
        ctx: &mut Context,
    ) -> V8PlanExec {
        exec_v8_scalar_plan(plan, args, host, ctx)
    }

    fn run(src: &str, args: &[BoaValue], host: &mut MockHost, ctx: &mut Context) -> V8PlanExec {
        let plan = compile(src);
        exec_plan(&plan, args, host, ctx)
    }

    fn value_of(exec: V8PlanExec) -> BoaValue {
        match exec {
            V8PlanExec::Value(value) => value,
            V8PlanExec::Throw(_) => panic!("expected value, got throw"),
            V8PlanExec::Bail => panic!("expected value, got bail"),
        }
    }

    fn num_of(exec: V8PlanExec) -> f64 {
        let value = value_of(exec);
        value
            .as_number()
            .unwrap_or_else(|| panic!("expected number, got {value:?}"))
    }

    fn str_of(exec: V8PlanExec) -> String {
        let value = value_of(exec);
        value
            .as_string()
            .expect("expected string")
            .to_std_string_lossy()
    }

    fn eval(ctx: &mut Context, script: &str) -> BoaValue {
        ctx.eval(Source::from_bytes(script.as_bytes()))
            .unwrap_or_else(|err| panic!("eval failed for {script}: {err}"))
    }

    fn str_val(text: &str) -> BoaValue {
        BoaValue::from(JsString::from(text))
    }

    fn assert_no_plan(src: &str) {
        assert!(
            compile_v8_scalar_plan(src).is_none(),
            "expected compile rejection for: {src}"
        );
    }

    #[test]
    fn positive_workload_patterns() {
        let mut ctx = Context::default();

        let mut host = MockHost::new(&[("acc", BoaValue::from(1))]);
        let plan = compile("step() { this.acc = (this.acc + 1) & 0xffff; return this.acc; }");
        assert!(plan.uses_this);
        assert!(plan.has_this_write);
        assert!(!plan.has_call_param);
        assert!(!plan.uses_str_slice);
        assert_eq!(plan.param_count, 0);
        assert_eq!(plan.this_props.len(), 1);
        assert_eq!(plan.this_props[0].as_ref(), "acc");
        assert_eq!(num_of(exec_plan(&plan, &[], &mut host, &mut ctx)), 2.0);
        assert_eq!(host.writes.len(), 1);
        assert_eq!(host.writes[0].0, "acc");
        assert_eq!(host.prop("acc").and_then(|v| v.as_number()), Some(2.0));

        let mut host = MockHost::new(&[("acc", BoaValue::from(65535))]);
        assert_eq!(num_of(exec_plan(&plan, &[], &mut host, &mut ctx)), 0.0);
        assert_eq!(host.prop("acc").and_then(|v| v.as_number()), Some(0.0));

        let mut host = MockHost::new(&[("acc", BoaValue::from(10))]);
        assert_eq!(
            num_of(run(
                "inc(n) { return (this.acc + n) | 0; }",
                &[BoaValue::from(5)],
                &mut host,
                &mut ctx
            )),
            15.0
        );
        assert!(host.writes.is_empty());

        let mut host = MockHost::new(&[]);
        assert_eq!(
            num_of(run(
                "combine(a, b, label) { return (a + b + label.length) | 0; }",
                &[BoaValue::from(1), BoaValue::from(2), str_val("hello")],
                &mut host,
                &mut ctx
            )),
            8.0
        );

        assert_eq!(
            num_of(run(
                "sum5(a, b, c, d, e) { return (a + b * 2 + c * 3 + d * 4 + e * 5) | 0; }",
                &[
                    BoaValue::from(1),
                    BoaValue::from(2),
                    BoaValue::from(3),
                    BoaValue::from(4),
                    BoaValue::from(5)
                ],
                &mut host,
                &mut ctx
            )),
            55.0
        );

        let mut host = MockHost::new(&[("a", BoaValue::from(2)), ("b", BoaValue::from(3))]);
        assert_eq!(
            num_of(run(
                "total() { return (this.a * 3 + this.b * 7) | 0; }",
                &[],
                &mut host,
                &mut ctx
            )),
            27.0
        );

        let mut host =
            MockHost::new(&[("calls", BoaValue::from(0)), ("base", BoaValue::from(100))]);
        let getter = compile(
            "get next() { this.calls = (this.calls + 1) & 0xffff; return (this.base + this.calls) | 0; }",
        );
        assert_eq!(num_of(exec_plan(&getter, &[], &mut host, &mut ctx)), 101.0);
        assert_eq!(host.prop("calls").and_then(|v| v.as_number()), Some(1.0));
        assert_eq!(num_of(exec_plan(&getter, &[], &mut host, &mut ctx)), 102.0);
        assert_eq!(host.prop("calls").and_then(|v| v.as_number()), Some(2.0));

        let mut host = MockHost::new(&[("base", BoaValue::from(0))]);
        let setter = compile("set next(v) { this.base = v & 0xffff; }");
        assert!(value_of(exec_plan(
            &setter,
            &[BoaValue::from(70000)],
            &mut host,
            &mut ctx
        ))
        .is_undefined());
        assert_eq!(host.prop("base").and_then(|v| v.as_number()), Some(4464.0));
        assert_eq!(host.writes.len(), 1);

        let mut host = MockHost::new(&[("base", BoaValue::from(10))]);
        assert_eq!(
            str_of(run(
                "get label() { return \"v\" + (this.base & 7); }",
                &[],
                &mut host,
                &mut ctx
            )),
            "v2"
        );

        let mut host = MockHost::new(&[("base", BoaValue::from(10))]);
        let label_setter = compile("set label(v) { this.base = (this.base + v.length) & 0xffff; }");
        assert!(value_of(exec_plan(
            &label_setter,
            &[str_val("abcde")],
            &mut host,
            &mut ctx
        ))
        .is_undefined());
        assert_eq!(host.prop("base").and_then(|v| v.as_number()), Some(15.0));

        let mut host = MockHost::new(&[("seed", BoaValue::from(4))]);
        assert_eq!(
            num_of(run(
                "baseMethod(n) { return (this.seed + n + 1) | 0; }",
                &[BoaValue::from(5)],
                &mut host,
                &mut ctx
            )),
            10.0
        );

        let mut host = MockHost::new(&[("seed", BoaValue::from(4))]);
        assert_eq!(
            num_of(run(
                "midMethod(n) { return (this.seed * 2 + n + 3) | 0; }",
                &[BoaValue::from(5)],
                &mut host,
                &mut ctx
            )),
            16.0
        );

        let mut host = MockHost::new(&[]);
        assert_eq!(
            str_of(run(
                "echoLong(prefix, text, suffix) { return `${prefix}|${text}|${suffix}`; }",
                &[str_val("left"), str_val("middle"), str_val("right")],
                &mut host,
                &mut ctx
            )),
            "left|middle|right"
        );

        let mut host = MockHost::new(&[]);
        assert_eq!(
            num_of(run(
                "function add(a, b) { return a + b; }",
                &[BoaValue::from(2), BoaValue::from(3)],
                &mut host,
                &mut ctx
            )),
            5.0
        );
        assert_eq!(
            num_of(run(
                "function(a) { return a * 2; }",
                &[BoaValue::from(4)],
                &mut host,
                &mut ctx
            )),
            8.0
        );
        assert_eq!(
            num_of(run(
                "method(a) { let x = a + 1; let y = x * 2; return y; }",
                &[BoaValue::from(2)],
                &mut host,
                &mut ctx
            )),
            6.0
        );
    }

    #[test]
    fn echo_wide_matches_boa_string_semantics() {
        let mut ctx = Context::default();
        let source = "echoWide(text, n) { return `Ω${text.slice(n % 7)}✓${text.length}`; }";
        let plan = compile(source);
        assert!(plan.uses_str_slice);
        let text = "café-漢字-😀-ΩΩ";
        let starts = [-15.0, -1.0, 0.0, 1.0, 2.0, 7.0, 8.0, 13.0, 100.0, f64::NAN];
        for start in starts {
            let mut host = MockHost::new(&[]);
            let result = str_of(exec_plan(
                &plan,
                &[str_val(text), BoaValue::from(start)],
                &mut host,
                &mut ctx,
            ));
            let script = format!(
                "(function(text, n) {{ return `Ω${{text.slice(n % 7)}}✓${{text.length}}`; }})({text:?}, {start:?})"
            );
            let expected_value = eval(&mut ctx, &script);
            let expected = expected_value
                .as_string()
                .expect("expected string")
                .to_std_string_lossy();
            assert_eq!(result, expected, "start {start}");
        }

        let mut host = MockHost::new(&[]).with_pristine(false);
        let outcome = exec_plan(
            &plan,
            &[str_val(text), BoaValue::from(1)],
            &mut host,
            &mut ctx,
        );
        assert!(matches!(outcome, V8PlanExec::Bail));
        assert!(host.writes.is_empty());
    }

    #[test]
    fn emit_with_call_param_and_post_call_semantics() {
        let mut ctx = Context::default();
        let source = "emit(evt, cb) { const id = evt.id; const len = evt.kind.length; const out = cb(evt, this.scale); return (out + id + len) | 0; }";
        let plan = compile(source);
        assert!(plan.has_call_param);
        assert!(!plan.has_this_write);
        assert!(plan.uses_this);
        let call_index = plan
            .ops
            .iter()
            .position(|op| matches!(op, V8PlanOp::CallParam { .. }))
            .expect("call op");
        for op in &plan.ops[call_index + 1..] {
            assert!(!matches!(
                op,
                V8PlanOp::LoadThisProp { .. }
                    | V8PlanOp::LoadObjProp { .. }
                    | V8PlanOp::LoadLength { .. }
                    | V8PlanOp::StrSlice1 { .. }
                    | V8PlanOp::SetThisProp { .. }
            ));
        }

        let evt = eval(&mut ctx, "({ id: 3, kind: 'abcd' })");
        let cb = eval(&mut ctx, "(function(e, scale) { return e.id + scale; })");
        let mut host = MockHost::new(&[("scale", BoaValue::from(10))]);
        assert_eq!(
            num_of(exec_plan(&plan, &[evt.clone(), cb], &mut host, &mut ctx)),
            20.0
        );
        assert!(host.writes.is_empty());

        let cb_throw = eval(
            &mut ctx,
            "(function(e, scale) { throw new TypeError('boom'); })",
        );
        let mut host = MockHost::new(&[("scale", BoaValue::from(10))]);
        let outcome = exec_plan(&plan, &[evt.clone(), cb_throw], &mut host, &mut ctx);
        assert!(matches!(outcome, V8PlanExec::Throw(_)));
        assert!(host.writes.is_empty());

        let cb_str = eval(&mut ctx, "(function() { return '5'; })");
        let mut host = MockHost::new(&[("scale", BoaValue::from(10))]);
        assert_eq!(
            num_of(exec_plan(
                &plan,
                &[evt.clone(), cb_str],
                &mut host,
                &mut ctx
            )),
            534.0
        );

        let cb_obj = eval(
            &mut ctx,
            "(function() { return { valueOf() { return 7; } }; })",
        );
        let mut host = MockHost::new(&[("scale", BoaValue::from(10))]);
        assert_eq!(
            num_of(exec_plan(
                &plan,
                &[evt.clone(), cb_obj],
                &mut host,
                &mut ctx
            )),
            14.0
        );

        let cb_obj_throw = eval(
            &mut ctx,
            "(function() { return { valueOf() { throw new Error('value'); } }; })",
        );
        let mut host = MockHost::new(&[("scale", BoaValue::from(10))]);
        let outcome = exec_plan(&plan, &[evt.clone(), cb_obj_throw], &mut host, &mut ctx);
        assert!(matches!(outcome, V8PlanExec::Throw(_)));

        let cb_simple = eval(&mut ctx, "(function() { return 1; })");
        let evt_getter = eval(&mut ctx, "({ get id() { return 5; }, kind: 'abcd' })");
        let mut host = MockHost::new(&[("scale", BoaValue::from(10))]);
        let outcome = exec_plan(&plan, &[evt_getter, cb_simple.clone()], &mut host, &mut ctx);
        assert!(matches!(outcome, V8PlanExec::Bail));
        assert!(host.writes.is_empty());

        let evt_obj = evt.as_object().expect("evt object");
        let mut host = MockHost::new(&[("scale", BoaValue::from(10))]).add_host_proxy(evt_obj);
        let outcome = exec_plan(
            &plan,
            &[evt.clone(), cb_simple.clone()],
            &mut host,
            &mut ctx,
        );
        assert!(matches!(outcome, V8PlanExec::Bail));
        assert!(host.writes.is_empty());

        let cb_obj_handle = cb_simple.as_object().expect("cb object");
        let mut host =
            MockHost::new(&[("scale", BoaValue::from(10))]).add_host_proxy(cb_obj_handle);
        let outcome = exec_plan(&plan, &[evt.clone(), cb_simple], &mut host, &mut ctx);
        assert!(matches!(outcome, V8PlanExec::Bail));
        assert!(host.writes.is_empty());

        let plan_zero = compile("f(cb) { return cb() | 0; }");
        let cb9 = eval(&mut ctx, "(function() { return 9; })");
        let mut host = MockHost::new(&[]);
        assert_eq!(
            num_of(exec_plan(&plan_zero, &[cb9], &mut host, &mut ctx)),
            9.0
        );

        let plan_three = compile("f(cb, a, b, c) { return cb(a, b, c) | 0; }");
        let cb_add3 = eval(&mut ctx, "(function(a, b, c) { return a + b + c; })");
        let mut host = MockHost::new(&[]);
        assert_eq!(
            num_of(exec_plan(
                &plan_three,
                &[
                    cb_add3,
                    BoaValue::from(1),
                    BoaValue::from(2),
                    BoaValue::from(3)
                ],
                &mut host,
                &mut ctx
            )),
            6.0
        );

        let mut host = MockHost::new(&[]);
        let outcome = exec_plan(&plan_zero, &[], &mut host, &mut ctx);
        assert!(matches!(outcome, V8PlanExec::Bail));
    }

    #[test]
    fn arrows_and_literals() {
        let mut ctx = Context::default();
        let mut host = MockHost::new(&[]);

        assert_eq!(
            num_of(run(
                "(a, b) => (a + b * 2) | 0",
                &[BoaValue::from(1), BoaValue::from(2)],
                &mut host,
                &mut ctx
            )),
            5.0
        );
        assert_eq!(
            num_of(run("x => x * 3", &[BoaValue::from(4)], &mut host, &mut ctx)),
            12.0
        );
        assert_eq!(
            num_of(run(
                "(a) => { const t = a + 1; return t * 2; }",
                &[BoaValue::from(5)],
                &mut host,
                &mut ctx
            )),
            12.0
        );

        let cases: &[(&str, &[f64], f64)] = &[
            ("f(a, b) { return a + b; }", &[2.0, 3.0], 5.0),
            ("f(a, b) { return a - b; }", &[2.0, 3.0], -1.0),
            ("f(a, b) { return a * b; }", &[2.5, 4.0], 10.0),
            ("f(a, b) { return a / b; }", &[5.0, 4.0], 1.25),
            ("f(a, b) { return a % b; }", &[7.0, 4.0], 3.0),
            ("f(a, b) { return a & b; }", &[6.0, 3.0], 2.0),
            ("f(a, b) { return a | b; }", &[6.0, 3.0], 7.0),
            ("f(a, b) { return a ^ b; }", &[5.0, 3.0], 6.0),
            ("f(a, b) { return a << b; }", &[3.0, 2.0], 12.0),
            ("f(a, b) { return a >> b; }", &[-8.0, 1.0], -4.0),
            ("f(a, b) { return a >>> b; }", &[-1.0, 1.0], 2147483647.0),
            ("f(a) { return -a; }", &[5.0], -5.0),
            ("f(a) { return +a; }", &[5.0], 5.0),
            ("f(a) { return ~a; }", &[0.0], -1.0),
            ("f(a) { return a + 0.25; }", &[1.0], 1.25),
            ("f() { return 0xffff; }", &[], 65535.0),
            ("f() { return 1e2; }", &[], 100.0),
            ("f(a) { return a + true + false + null; }", &[2.0], 3.0),
        ];
        for &(source, args, expected) in cases {
            let boa_args: Vec<BoaValue> = args.iter().map(|&n| BoaValue::from(n)).collect();
            assert_eq!(
                num_of(run(source, &boa_args, &mut host, &mut ctx)),
                expected,
                "source {source}"
            );
        }
        assert_eq!(
            num_of(run(
                "f(a) { return +a + 1; }",
                &[str_val("41")],
                &mut host,
                &mut ctx
            )),
            42.0
        );

        assert_eq!(
            value_of(run("f() { return true; }", &[], &mut host, &mut ctx)).as_boolean(),
            Some(true)
        );
        assert_eq!(
            value_of(run("f() { return false; }", &[], &mut host, &mut ctx)).as_boolean(),
            Some(false)
        );
        assert!(value_of(run("f() { return null; }", &[], &mut host, &mut ctx)).is_null());
        assert!(value_of(run("f() {}", &[], &mut host, &mut ctx)).is_undefined());
        assert!(value_of(run("f() { return\n}", &[], &mut host, &mut ctx)).is_undefined());
        assert!(value_of(run("f() { return; }", &[], &mut host, &mut ctx)).is_undefined());
        assert_eq!(
            num_of(run("f() { return 7 }", &[], &mut host, &mut ctx)),
            7.0
        );
        assert!(value_of(run("get x() {}", &[], &mut host, &mut ctx)).is_undefined());
        assert_eq!(
            str_of(run(
                r#"f() { return 'a\'b\n\t\r\\'; }"#,
                &[],
                &mut host,
                &mut ctx
            )),
            "a'b\n\t\r\\"
        );
        assert_eq!(
            str_of(run(r#"f() { return "it's"; }"#, &[], &mut host, &mut ctx)),
            "it's"
        );
        assert_eq!(
            str_of(run("f() { return `plain`; }", &[], &mut host, &mut ctx)),
            "plain"
        );
        assert_eq!(
            str_of(run("f() { return ``; }", &[], &mut host, &mut ctx)),
            ""
        );
    }

    #[test]
    fn runtime_bails_with_zero_mutations() {
        let mut ctx = Context::default();

        let plan = compile("step() { this.acc = (this.acc + 1) & 0xffff; return this.acc; }");
        let mut host = MockHost::new(&[("acc", BoaValue::from(1))]).set_writable("acc", false);
        let outcome = exec_plan(&plan, &[], &mut host, &mut ctx);
        assert!(matches!(outcome, V8PlanExec::Bail));
        assert!(host.writes.is_empty());
        assert_eq!(host.prop("acc").and_then(|v| v.as_number()), Some(1.0));

        let getter = compile(
            "get next() { this.calls = (this.calls + 1) & 0xffff; return (this.base + this.calls) | 0; }",
        );
        let mut host = MockHost::new(&[("calls", BoaValue::from(0))]);
        let outcome = exec_plan(&getter, &[], &mut host, &mut ctx);
        assert!(matches!(outcome, V8PlanExec::Bail));
        assert!(host.writes.is_empty());
        assert_eq!(host.can_write_calls, 1);
        assert_eq!(host.prop("calls").and_then(|v| v.as_number()), Some(0.0));

        let mut host = MockHost::new(&[]);
        let outcome = exec_plan(
            &compile("inc(n) { return (this.acc + n) | 0; }"),
            &[BoaValue::from(1)],
            &mut host,
            &mut ctx,
        );
        assert!(matches!(outcome, V8PlanExec::Bail));
        assert!(host.writes.is_empty());

        let pair = compile("pair() { this.a = 1; this.b = 2; return this.a; }");
        let mut host = MockHost::new(&[("a", BoaValue::from(0)), ("b", BoaValue::from(0))])
            .set_writable("b", false);
        let outcome = exec_plan(&pair, &[], &mut host, &mut ctx);
        assert!(matches!(outcome, V8PlanExec::Bail));
        assert!(host.writes.is_empty());
        assert_eq!(host.prop("a").and_then(|v| v.as_number()), Some(0.0));
        assert_eq!(host.prop("b").and_then(|v| v.as_number()), Some(0.0));

        let mut host = MockHost::new(&[("a", BoaValue::from(0)), ("b", BoaValue::from(0))]);
        assert_eq!(num_of(exec_plan(&pair, &[], &mut host, &mut ctx)), 1.0);
        assert_eq!(host.writes.len(), 2);
        assert_eq!(host.writes[0].0, "a");
        assert_eq!(host.writes[1].0, "b");
        assert_eq!(host.prop("a").and_then(|v| v.as_number()), Some(1.0));
        assert_eq!(host.prop("b").and_then(|v| v.as_number()), Some(2.0));

        let mut host = MockHost::new(&[]);
        let outcome = run(
            "f(x) { return x.length; }",
            &[BoaValue::from(7)],
            &mut host,
            &mut ctx,
        );
        assert!(matches!(outcome, V8PlanExec::Bail));
        let arr = eval(&mut ctx, "[]");
        let outcome = run("f(x) { return x.length; }", &[arr], &mut host, &mut ctx);
        assert!(matches!(outcome, V8PlanExec::Bail));

        let mut host = MockHost::new(&[]).with_pristine(false);
        let outcome = run(
            "f(s) { return s.slice(1); }",
            &[str_val("abcd")],
            &mut host,
            &mut ctx,
        );
        assert!(matches!(outcome, V8PlanExec::Bail));

        let mut host = MockHost::new(&[("x", BoaValue::from(0))]).with_pristine(false);
        let outcome = run(
            "f(s) { this.x = 1; return s.slice(1); }",
            &[str_val("abcd")],
            &mut host,
            &mut ctx,
        );
        assert!(matches!(outcome, V8PlanExec::Bail));
        assert!(host.writes.is_empty());
        assert_eq!(host.prop("x").and_then(|v| v.as_number()), Some(0.0));

        let obj = eval(
            &mut ctx,
            "globalThis.__hits = 0; ({ valueOf() { globalThis.__hits++; return 1; } })",
        );
        let mut host = MockHost::new(&[]);
        let outcome = run(
            "f(a) { return a + 1; }",
            &[obj.clone()],
            &mut host,
            &mut ctx,
        );
        assert!(matches!(outcome, V8PlanExec::Bail));
        assert_eq!(eval(&mut ctx, "globalThis.__hits").as_number(), Some(0.0));
        let outcome = run("f(a) { return -a; }", &[obj], &mut host, &mut ctx);
        assert!(matches!(outcome, V8PlanExec::Bail));
        assert_eq!(eval(&mut ctx, "globalThis.__hits").as_number(), Some(0.0));

        let proxy = eval(&mut ctx, "new Proxy({ x: 1 }, {})");
        let mut host = MockHost::new(&[]);
        let outcome = run("f(o) { return o.x; }", &[proxy], &mut host, &mut ctx);
        assert!(matches!(outcome, V8PlanExec::Bail));

        let obj_arg = eval(&mut ctx, "({})");
        let mut host = MockHost::new(&[("x", BoaValue::from(0))]);
        let outcome = run(
            "f(o) { this.x = o; return 1; }",
            &[obj_arg],
            &mut host,
            &mut ctx,
        );
        assert!(matches!(outcome, V8PlanExec::Bail));
        assert!(host.writes.is_empty());
        assert_eq!(host.prop("x").and_then(|v| v.as_number()), Some(0.0));
    }

    #[test]
    fn compile_rejections() {
        let rejected = [
            "mix(a, b) { return (Math.imul(a, 7) + b) | 0; }",
            "f() { return x; }",
            "f() { return undefined; }",
            "f() { return NaN; }",
            "f() { return Infinity; }",
            "f() { return globalThis; }",
            "f() { return arguments; }",
            "f() { return eval; }",
            "f() { return new Object(); }",
            "function* f() {}",
            "class A {}",
            "async function f() { return 1; }",
            "async () => 1",
            "f() { return [native code]; }",
            "f(a = 1) {}",
            "f(...a) {}",
            "f({a}) {}",
            "f([a]) {}",
            "f(a, a) {}",
            "f(eval) {}",
            "f(arguments) {}",
            "f(undefined) {}",
            "f(true) {}",
            "f(null) {}",
            "f(a, b, c, d, e, g) {}",
            "() => this.x",
            "x => this.x",
            "(x) => { return this.x; }",
            "() => { this.x = 1; }",
            "f(a) { if (a) { return 1; } return 2; }",
            "f() { for (;;) {} }",
            "f() { while (true) {} }",
            "f() { do {} while (true); }",
            "f() { switch (1) {} }",
            "f() { try {} catch (e) {} }",
            "f() { throw 1; }",
            "f() { with (this) {} }",
            "f(a, b) { return a ? b : 0; }",
            "f(a, b) { return a && b; }",
            "f(a, b) { return a || b; }",
            "f(cb) { const r = cb(); this.x = r; return r; }",
            "f(cb) { const r = cb(); return this.x + r; }",
            "f(cb, s) { const r = cb(); return s.length + r; }",
            "f(cb, s) { const r = cb(); return s.slice(1) + r; }",
            "f(cb, o) { const r = cb(); return o.x + r; }",
            "f(a, b) { return a() + b(); }",
            "f(o) { return o.m(); }",
            "f(x) { return x.slice(); }",
            "f(x) { return x.slice(1, 2); }",
            "f(x) { return x.slice(1,); }",
            "f(x) { return this[x]; }",
            "f(x) { return x?.y; }",
            "f(x) { return x[0]; }",
            "f() { var x = 1; }",
            "f(x) { x = 1; }",
            "f(x) { x++; }",
            "f(x) { x += 1; }",
            "f() { delete this.x; }",
            "f() { return 1; return 2; }",
            "f() { return 1; const x = 2; }",
            "f() { const x = y; return x; }",
            "f(a) { const a = 1; return a; }",
            "f() { const a = 1; const a = 2; return a; }",
            "f() { const undefined = 1; return undefined; }",
            "f() { return this; }",
            "f() { return this.x.y; }",
            "f(obj) { return obj.a.b; }",
            "f() { return (this.x = 1); }",
            "f() { return 1, 2; }",
            "f() { return this.a + this.b + this.c + this.d + this.e; }",
            "f() { return this.__proto__; }",
            "f(o) { return o.__proto__; }",
            r#"f() { return "\u0041"; }"#,
            r#"f() { return "\x41"; }"#,
            "f() { return 1e; }",
            "f() { return 0x; }",
            "f() { return 1n; }",
            "f() { return 010; }",
            "f() { return 010.5; }",
            "f() { return 1_000; }",
            "f() { return\n1; }",
            "",
            "   ",
            "f()",
            "f() {",
            "f() { return 1;",
            "f() { return 1 } extra",
            "f() { ; }",
        ];
        for source in rejected {
            assert_no_plan(source);
        }

        let thirteen_write_stmts = format!("f() {{ {} }}", "this.a = 1;".repeat(13));
        assert_no_plan(&thirteen_write_stmts);

        let nine_locals = "f() { const a0 = 1; const a1 = 2; const a2 = 3; const a3 = 4; const a4 = 5; const a5 = 6; const a6 = 7; const a7 = 8; const a8 = 9; return a0; }";
        assert_no_plan(nine_locals);

        let too_many_ops = format!("f(a) {{ return {}a; }}", "a + ".repeat(30));
        assert_no_plan(&too_many_ops);

        let too_long = format!("f() {{ return 1; }}{}", " ".repeat(MAX_SRC_LEN));
        assert!(too_long.len() > MAX_SRC_LEN);
        assert_no_plan(&too_long);
    }
}
