// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Compiles a strictly bounded V8 function subset into a pure-data scalar plan.
//! Plans hold no GC roots, use the Boa host trait seam for `this` and proxies,
//! and reject any free identifier or unsupported syntax before execution.

use boa_engine::{
    object::JsObject,
    property::PropertyKey,
    string::JsStr,
    value::{JsVariant, Numeric},
    Context, JsBigInt, JsError, JsString, JsValue as BoaValue,
};

const MAX_SRC_LEN: usize = 512;
const MAX_STMTS: usize = 12;
const MAX_LOCALS: usize = 8;
const MAX_PARAMS: usize = 5;
const MAX_OPS: usize = 48;
const MAX_REGS: usize = 16;
const SMALL_REGS: usize = 8;
pub(crate) const MAX_THIS_PROPS: usize = 4;
const MAX_OBJ_PROPS: usize = 8;
const MAX_STR_LITS: usize = 16;
const MAX_NUM_LITS: usize = 32;
const MAX_CALL_ARGS: usize = 3;
const MAX_CONCAT_PARTS: usize = 6;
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
    LoadUndefined {
        dst: u8,
    },
    LoadArg {
        dst: u8,
        arg: u8,
    },
    LoadArgLen {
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
    LoadDynProp {
        dst: u8,
        obj: u8,
        key: u8,
    },
    SetDynProp {
        obj: u8,
        key: u8,
        val: u8,
    },
    ToStringPrim {
        dst: u8,
        src: u8,
    },
    LogicalOrStr {
        dst: u8,
        src: u8,
        lit: u8,
    },
    SelectUndef {
        dst: u8,
        cond: u8,
        when_undef: u8,
        otherwise: u8,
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
    MathImul {
        dst: u8,
        lhs: u8,
        rhs: u8,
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
    ConcatMany {
        dst: u8,
        parts: [u8; MAX_CONCAT_PARTS],
        len: u8,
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
    pub(crate) uses_math_imul: bool,
    pub(crate) uses_string_ctor: bool,
    pub(crate) has_call_param: bool,
    pub(crate) is_pure_num: bool,
    pub(crate) brand_method: Option<Box<str>>,
    pub(crate) this_props: Vec<Box<str>>,
    pub(crate) obj_props: Vec<Box<str>>,
    pub(crate) obj_prop_keys: Vec<PropertyKey>,
    pub(crate) str_lits: Vec<Box<str>>,
    pub(crate) str_lit_js: Vec<JsString>,
    pub(crate) num_lits: Vec<f64>,
    pub(crate) ops: Vec<V8PlanOp>,
}

#[derive(Debug)]
pub(crate) struct PureCtorField {
    pub(crate) key: Box<str>,
    pub(crate) plan: V8ScalarPlan,
}

#[derive(Debug)]
pub(crate) struct PureCtorPlan {
    pub(crate) param_count: u8,
    pub(crate) uses_math_imul: bool,
    pub(crate) fields: Vec<PureCtorField>,
}

#[derive(Debug)]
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
    fn math_imul_pristine(&self) -> bool;
    fn read_proxy_prop(
        &mut self,
        obj: &JsObject,
        prop_idx: usize,
        prop_name: &str,
        ctx: &mut Context,
    ) -> Option<BoaValue> {
        let _ = (obj, prop_idx, prop_name, ctx);
        None
    }
    fn read_proxy_dyn_prop(
        &mut self,
        obj: &JsObject,
        key: &JsString,
        ctx: &mut Context,
    ) -> Option<BoaValue> {
        let _ = (obj, key, ctx);
        None
    }
    fn write_proxy_dyn_prop(
        &mut self,
        obj: &JsObject,
        key: &JsString,
        val: BoaValue,
        ctx: &mut Context,
    ) -> bool {
        let _ = (obj, key, val, ctx);
        false
    }
    fn string_ctor_pristine(&self) -> bool {
        false
    }
    fn brand_pristine(&self) -> bool {
        false
    }
}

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

pub(crate) fn exec_v8_scalar_plan<H: V8PlanHost>(
    plan: &V8ScalarPlan,
    args: &[BoaValue],
    host: &mut H,
    ctx: &mut Context,
) -> V8PlanExec {
    let outcome = if plan.reg_count as usize <= SMALL_REGS {
        let mut regs: [BoaValue; SMALL_REGS] = std::array::from_fn(|_| BoaValue::undefined());
        exec_plan_inner(plan, args, &mut regs, host, ctx)
    } else {
        let mut regs: [BoaValue; MAX_REGS] = std::array::from_fn(|_| BoaValue::undefined());
        exec_plan_inner(plan, args, &mut regs, host, ctx)
    };
    match outcome {
        Ok(value) => V8PlanExec::Value(value),
        Err(outcome) => outcome,
    }
}

fn exec_plan_inner<H: V8PlanHost>(
    plan: &V8ScalarPlan,
    args: &[BoaValue],
    regs: &mut [BoaValue],
    host: &mut H,
    ctx: &mut Context,
) -> Result<BoaValue, V8PlanExec> {
    if plan.uses_math_imul && !host.math_imul_pristine() {
        return Err(V8PlanExec::Bail);
    }
    if plan.brand_method.is_some() && !host.brand_pristine() {
        return Err(V8PlanExec::Bail);
    }
    let mut staged: [Option<BoaValue>; MAX_THIS_PROPS] = std::array::from_fn(|_| None);
    let mut dirty_mask = 0u8;
    let mut side_effect_ran = false;
    for op in &plan.ops {
        match *op {
            V8PlanOp::LoadNum { dst, lit } => {
                regs[dst as usize] = BoaValue::from(plan.num_lits[lit as usize]);
            }
            V8PlanOp::LoadStr { dst, lit } => {
                regs[dst as usize] = BoaValue::from(plan.str_lit_js[lit as usize].clone());
            }
            V8PlanOp::LoadBool { dst, val } => {
                regs[dst as usize] = BoaValue::from(val);
            }
            V8PlanOp::LoadNull { dst } => {
                regs[dst as usize] = BoaValue::null();
            }
            V8PlanOp::LoadUndefined { dst } => {
                regs[dst as usize] = BoaValue::undefined();
            }
            V8PlanOp::LoadArg { dst, arg } => {
                let value = args
                    .get(arg as usize)
                    .cloned()
                    .unwrap_or_else(BoaValue::undefined);
                regs[dst as usize] = value;
            }
            V8PlanOp::LoadArgLen { dst, arg } => {
                let value = args
                    .get(arg as usize)
                    .cloned()
                    .unwrap_or_else(BoaValue::undefined);
                let Some(string) = value.as_string() else {
                    return Err(V8PlanExec::Bail);
                };
                let Ok(length) = i32::try_from(string.len()) else {
                    return Err(V8PlanExec::Bail);
                };
                regs[dst as usize] = BoaValue::from(length);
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
                dirty_mask |= 1u8 << idx;
            }
            V8PlanOp::LoadObjProp { dst, src, prop } => {
                let value = exec_load_obj_prop(
                    &regs[src as usize],
                    prop as usize,
                    plan.obj_props[prop as usize].as_ref(),
                    &plan.obj_prop_keys[prop as usize],
                    host,
                    ctx,
                )?;
                regs[dst as usize] = value;
            }
            V8PlanOp::LoadDynProp { dst, obj, key } => {
                let value =
                    exec_load_dyn_prop(&regs[obj as usize], &regs[key as usize], host, ctx)?;
                regs[dst as usize] = value;
            }
            V8PlanOp::SetDynProp { obj, key, val } => {
                if side_effect_ran || dirty_mask != 0 {
                    return Err(V8PlanExec::Bail);
                }
                let value = regs[val as usize].clone();
                exec_set_dyn_prop(&regs[obj as usize], &regs[key as usize], value, host, ctx)?;
                side_effect_ran = true;
            }
            V8PlanOp::ToStringPrim { dst, src } => {
                let value = exec_to_string_prim(&regs[src as usize], host, ctx)?;
                regs[dst as usize] = value;
            }
            V8PlanOp::LogicalOrStr { dst, src, lit } => {
                regs[dst as usize] = if regs[src as usize].to_boolean() {
                    regs[src as usize].clone()
                } else {
                    BoaValue::from(plan.str_lit_js[lit as usize].clone())
                };
            }
            V8PlanOp::SelectUndef {
                dst,
                cond,
                when_undef,
                otherwise,
            } => {
                let src = if regs[cond as usize].is_undefined() {
                    when_undef
                } else {
                    otherwise
                };
                regs[dst as usize] = regs[src as usize].clone();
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
            V8PlanOp::MathImul { dst, lhs, rhs } => {
                let left = regs[lhs as usize].clone();
                let right = regs[rhs as usize].clone();
                let result = exec_math_imul(&left, &right, ctx, side_effect_ran)?;
                regs[dst as usize] = result;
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
                let mut out_keys = [None, None];
                if let Some((value, _mutated, _)) = callee.ks_try_call_small_scalar_plan_purity(
                    &BoaValue::undefined(),
                    &call_args[..argc as usize],
                    ctx,
                    &mut out_keys,
                ) {
                    regs[dst as usize] = value;
                    side_effect_ran = true;
                    continue;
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
            V8PlanOp::ConcatMany { dst, parts, len } => {
                let result =
                    exec_concat_many(&regs[..], &parts[..len as usize], ctx, side_effect_ran)?;
                regs[dst as usize] = result;
            }
            V8PlanOp::Return { src } => {
                let value = regs[src as usize].clone();
                if dirty_mask != 0 {
                    commit_staged_writes(plan, &mut staged, host)?;
                }
                return Ok(value);
            }
            V8PlanOp::ReturnUndefined => {
                if dirty_mask != 0 {
                    commit_staged_writes(plan, &mut staged, host)?;
                }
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

fn exec_load_obj_prop<H: V8PlanHost>(
    value: &BoaValue,
    prop_idx: usize,
    prop_name: &str,
    key: &PropertyKey,
    host: &mut H,
    ctx: &mut Context,
) -> Result<BoaValue, V8PlanExec> {
    let Some(obj) = value.as_object() else {
        return Err(V8PlanExec::Bail);
    };
    if host.is_host_proxy(&obj) {
        return host
            .read_proxy_prop(&obj, prop_idx, prop_name, ctx)
            .ok_or(V8PlanExec::Bail);
    }
    if !obj.is_ordinary() {
        return Err(V8PlanExec::Bail);
    }
    let value = {
        let Ok(borrowed) = obj.try_borrow() else {
            return Err(V8PlanExec::Bail);
        };
        let descriptor = borrowed.properties().get(key);
        let value = match descriptor {
            Some(descriptor) if descriptor.is_data_descriptor() => descriptor.value().cloned(),
            _ => None,
        };
        drop(borrowed);
        value
    };
    value.ok_or(V8PlanExec::Bail)
}

fn exec_load_dyn_prop<H: V8PlanHost>(
    obj_value: &BoaValue,
    key_value: &BoaValue,
    host: &mut H,
    ctx: &mut Context,
) -> Result<BoaValue, V8PlanExec> {
    let Some(obj) = obj_value.as_object() else {
        return Err(V8PlanExec::Bail);
    };
    if !host.is_host_proxy(&obj) {
        return Err(V8PlanExec::Bail);
    }
    let Some(key) = key_value.as_string() else {
        return Err(V8PlanExec::Bail);
    };
    host.read_proxy_dyn_prop(&obj, &key, ctx)
        .ok_or(V8PlanExec::Bail)
}

fn exec_set_dyn_prop<H: V8PlanHost>(
    obj_value: &BoaValue,
    key_value: &BoaValue,
    value: BoaValue,
    host: &mut H,
    ctx: &mut Context,
) -> Result<(), V8PlanExec> {
    let Some(obj) = obj_value.as_object() else {
        return Err(V8PlanExec::Bail);
    };
    if !host.is_host_proxy(&obj) {
        return Err(V8PlanExec::Bail);
    }
    let Some(key) = key_value.as_string() else {
        return Err(V8PlanExec::Bail);
    };
    if host.write_proxy_dyn_prop(&obj, &key, value, ctx) {
        Ok(())
    } else {
        Err(V8PlanExec::Bail)
    }
}

fn exec_to_string_prim<H: V8PlanHost>(
    value: &BoaValue,
    host: &H,
    ctx: &mut Context,
) -> Result<BoaValue, V8PlanExec> {
    if !host.string_ctor_pristine() {
        return Err(V8PlanExec::Bail);
    }
    let string = match value.variant() {
        JsVariant::String(s) => s,
        JsVariant::Integer32(n) => {
            let mut buf = [0u8; 16];
            let start = write_i32_ascii(n, &mut buf);
            JsString::from(JsStr::latin1(&buf[start as usize..]))
        }
        JsVariant::Float64(f) => BoaValue::from(f)
            .to_string(ctx)
            .map_err(|_| V8PlanExec::Bail)?,
        JsVariant::Boolean(b) => JsString::from(if b { "true" } else { "false" }),
        JsVariant::Null => JsString::from("null"),
        JsVariant::Undefined => JsString::from("undefined"),
        _ => return Err(V8PlanExec::Bail),
    };
    Ok(BoaValue::from(string))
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

#[inline]
fn plan_op_is_pure_num(op: &V8PlanOp) -> bool {
    matches!(
        op,
        V8PlanOp::LoadNum { .. }
            | V8PlanOp::LoadArg { .. }
            | V8PlanOp::LoadArgLen { .. }
            | V8PlanOp::LoadReg { .. }
            | V8PlanOp::LoadThisProp { .. }
            | V8PlanOp::SetThisProp { .. }
            | V8PlanOp::Unary { .. }
            | V8PlanOp::Binary { .. }
            | V8PlanOp::MathImul { .. }
            | V8PlanOp::Return { .. }
            | V8PlanOp::ReturnUndefined
    )
}

#[inline]
pub(crate) fn exec_v8_pure_num_plan(
    plan: &V8ScalarPlan,
    args: &[BoaValue],
    this_vals: &mut [f64; MAX_THIS_PROPS],
    this_writable: u8,
    math_imul_ok: bool,
) -> Option<(BoaValue, u8)> {
    if !plan.is_pure_num || (plan.uses_math_imul && !math_imul_ok) {
        return None;
    }
    if plan.reg_count as usize <= SMALL_REGS {
        let mut regs = [0.0f64; SMALL_REGS];
        exec_pure_num_ops(plan, args, &mut regs, this_vals, this_writable)
    } else {
        let mut regs = [0.0f64; MAX_REGS];
        exec_pure_num_ops(plan, args, &mut regs, this_vals, this_writable)
    }
}

#[inline(always)]
fn exec_pure_num_ops(
    plan: &V8ScalarPlan,
    args: &[BoaValue],
    regs: &mut [f64],
    this_vals: &mut [f64; MAX_THIS_PROPS],
    this_writable: u8,
) -> Option<(BoaValue, u8)> {
    let mut staged = [0.0f64; MAX_THIS_PROPS];
    let mut dirty_mask = 0u8;
    for op in &plan.ops {
        match *op {
            V8PlanOp::LoadNum { dst, lit } => {
                regs[dst as usize] = plan.num_lits[lit as usize];
            }
            V8PlanOp::LoadArg { dst, arg } => {
                let n = match args.get(arg as usize).map(BoaValue::variant) {
                    Some(JsVariant::Integer32(i)) => f64::from(i),
                    Some(JsVariant::Float64(f)) => f,
                    _ => return None,
                };
                regs[dst as usize] = n;
            }
            V8PlanOp::LoadArgLen { dst, arg } => {
                let Some(s) = args.get(arg as usize).and_then(BoaValue::as_string) else {
                    return None;
                };
                let Ok(length) = i32::try_from(s.len()) else {
                    return None;
                };
                regs[dst as usize] = f64::from(length);
            }
            V8PlanOp::LoadReg { dst, src } => {
                regs[dst as usize] = regs[src as usize];
            }
            V8PlanOp::LoadThisProp { dst, prop } => {
                let idx = prop as usize;
                regs[dst as usize] = if (dirty_mask & (1u8 << idx)) != 0 {
                    staged[idx]
                } else {
                    this_vals[idx]
                };
            }
            V8PlanOp::SetThisProp { prop, src } => {
                let idx = prop as usize;
                if (this_writable & (1u8 << idx)) == 0 {
                    return None;
                }
                staged[idx] = regs[src as usize];
                dirty_mask |= 1u8 << idx;
            }
            V8PlanOp::Unary { dst, op, src } => {
                let v = regs[src as usize];
                regs[dst as usize] = match op {
                    V8UnaryOp::Plus => v,
                    V8UnaryOp::Neg => -v,
                    V8UnaryOp::BitNot => f64::from(!f64_to_i32(v)),
                };
            }
            V8PlanOp::Binary { dst, op, lhs, rhs } => {
                let a = regs[lhs as usize];
                let b = regs[rhs as usize];
                regs[dst as usize] = match op {
                    V8BinaryOp::Add => a + b,
                    V8BinaryOp::Sub => a - b,
                    V8BinaryOp::Mul => a * b,
                    V8BinaryOp::Div => a / b,
                    V8BinaryOp::Rem => (a % b).copysign(a),
                    V8BinaryOp::BitAnd => f64::from(f64_to_i32(a) & f64_to_i32(b)),
                    V8BinaryOp::BitOr => f64::from(f64_to_i32(a) | f64_to_i32(b)),
                    V8BinaryOp::BitXor => f64::from(f64_to_i32(a) ^ f64_to_i32(b)),
                    V8BinaryOp::Shl => {
                        f64::from(f64_to_i32(a).wrapping_shl(f64_to_i32(b) as u32 & 31))
                    }
                    V8BinaryOp::Shr => {
                        f64::from(f64_to_i32(a).wrapping_shr(f64_to_i32(b) as u32 & 31))
                    }
                    V8BinaryOp::Ushr => {
                        f64::from((f64_to_i32(a) as u32).wrapping_shr(f64_to_i32(b) as u32 & 31))
                    }
                };
            }
            V8PlanOp::MathImul { dst, lhs, rhs } => {
                let a = f64_to_i32(regs[lhs as usize]);
                let b = f64_to_i32(regs[rhs as usize]);
                regs[dst as usize] = f64::from(a.wrapping_mul(b));
            }
            V8PlanOp::Return { src } => {
                if dirty_mask != 0 {
                    for idx in 0..MAX_THIS_PROPS {
                        if (dirty_mask & (1u8 << idx)) != 0 {
                            this_vals[idx] = staged[idx];
                        }
                    }
                }
                let v = regs[src as usize];
                let i = v as i32;
                let val = if f64::from(i) == v && !(i == 0 && v.is_sign_negative()) {
                    BoaValue::from(i)
                } else {
                    BoaValue::from(v)
                };
                return Some((val, dirty_mask));
            }
            V8PlanOp::ReturnUndefined => {
                if dirty_mask != 0 {
                    for idx in 0..MAX_THIS_PROPS {
                        if (dirty_mask & (1u8 << idx)) != 0 {
                            this_vals[idx] = staged[idx];
                        }
                    }
                }
                return Some((BoaValue::undefined(), dirty_mask));
            }
            _ => return None,
        }
    }
    None
}

#[inline]
fn f64_to_i32(x: f64) -> i32 {
    if x >= -2147483648.0 && x < 2147483648.0 {
        return x as i32;
    }
    f64_to_i32_slow(x)
}

#[cold]
#[inline(never)]
fn f64_to_i32_slow(x: f64) -> i32 {
    if !x.is_finite() {
        return 0;
    }
    x.trunc().rem_euclid(4294967296.0) as u32 as i32
}

const MAX_CTOR_PARAMS: usize = 3;

pub(crate) fn compile_pure_v8_ctor_plan(source: &str) -> Option<PureCtorPlan> {
    if source.len() > MAX_SRC_LEN {
        return None;
    }
    if source.bytes().any(|byte| byte == b'#' || byte == b'`') {
        return None;
    }
    let mut parser = PureCtorParser::new(source);
    parser.parse()?;
    let param_len = parser.params.len();
    let params_src = parser.params.join(", ");
    let param_count = u8::try_from(param_len).ok()?;
    let mut fields = Vec::with_capacity(parser.fields.len());
    let mut uses_math_imul = false;
    for (key, expr) in parser.fields {
        let synth = format!("function ({params_src}) {{ return ({expr}); }}");
        let plan = compile_v8_scalar_plan(&synth)?;
        if usize::from(plan.param_count) != param_len || !is_pure_ctor_field_plan(&plan) {
            return None;
        }
        uses_math_imul |= plan.uses_math_imul;
        fields.push(PureCtorField { key, plan });
    }
    if fields.is_empty() || fields.len() > MAX_THIS_PROPS {
        return None;
    }
    Some(PureCtorPlan {
        param_count,
        uses_math_imul,
        fields,
    })
}

fn is_pure_ctor_field_plan(plan: &V8ScalarPlan) -> bool {
    plan.is_pure_num
        && !plan.uses_this
        && !plan.has_this_write
        && !plan.uses_string_ctor
        && plan.brand_method.is_none()
        && plan.this_props.is_empty()
        && plan.obj_props.is_empty()
        && !plan.uses_str_slice
        && !plan.has_call_param
        && !plan
            .ops
            .iter()
            .any(|op| matches!(op, V8PlanOp::LoadArgLen { .. }))
}

pub(crate) fn exec_pure_v8_ctor_plan(
    plan: &PureCtorPlan,
    args: &[BoaValue],
    math_imul_ok: bool,
) -> Option<[f64; MAX_THIS_PROPS]> {
    if plan.uses_math_imul && !math_imul_ok {
        return None;
    }
    if plan.fields.is_empty() || plan.fields.len() > MAX_THIS_PROPS {
        return None;
    }
    for arg in args {
        if !matches!(
            arg.variant(),
            JsVariant::Integer32(_) | JsVariant::Float64(_)
        ) {
            return None;
        }
    }
    let mut out = [0.0f64; MAX_THIS_PROPS];
    for (index, field) in plan.fields.iter().enumerate() {
        let mut dummy = [0.0f64; MAX_THIS_PROPS];
        let (value, dirty) = exec_v8_pure_num_plan(&field.plan, args, &mut dummy, 0, math_imul_ok)?;
        if dirty != 0 {
            return None;
        }
        out[index] = match value.variant() {
            JsVariant::Integer32(int) => f64::from(int),
            JsVariant::Float64(float) => float,
            _ => return None,
        };
    }
    Some(out)
}

struct PureCtorParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    params: Vec<&'a str>,
    fields: Vec<(Box<str>, &'a str)>,
}

impl<'a> PureCtorParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            params: Vec::new(),
            fields: Vec::new(),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn starts_with(&self, text: &str) -> bool {
        self.src[self.pos..].starts_with(text)
    }

    fn skip_ws(&mut self) {
        while let Some(byte) = self.peek() {
            if is_pure_space(byte) {
                self.pos += 1;
            } else {
                break;
            }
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

    fn parse(&mut self) -> Option<()> {
        self.skip_ws();
        let keyword = self.read_ident_raw()?;
        match keyword {
            "class" => self.parse_class(),
            "function" => self.parse_function(),
            _ => None,
        }?;
        self.skip_ws();
        if self.pos == self.bytes.len() {
            Some(())
        } else {
            None
        }
    }

    fn parse_class(&mut self) -> Option<()> {
        self.skip_ws();
        let class_name = self.read_ident_raw()?;
        if !is_valid_binding_ident(class_name) {
            return None;
        }
        self.skip_ws();
        if self.peek() != Some(b'{') {
            return None;
        }
        self.pos += 1;
        let mut ctor_seen = false;
        loop {
            self.skip_class_trivia()?;
            match self.peek() {
                None => return None,
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                Some(_) => {}
            }
            let member = self.read_ident_raw()?;
            if member == "static" || member == "async" {
                return None;
            }
            let mut member_name = member;
            let mut accessor = false;
            if (member_name == "get" || member_name == "set")
                && self.peek().is_some_and(is_pure_space)
            {
                self.skip_ws();
                let acc_name = self.read_ident_raw()?;
                if acc_name == "static" || acc_name == "async" || acc_name == "constructor" {
                    return None;
                }
                member_name = acc_name;
                accessor = true;
            }
            self.skip_ws();
            if self.peek() != Some(b'(') {
                return None;
            }
            if !accessor && member_name == "constructor" {
                if ctor_seen {
                    return None;
                }
                ctor_seen = true;
                self.parse_params()?;
                self.skip_ws();
                if self.peek() != Some(b'{') {
                    return None;
                }
                self.pos += 1;
                self.parse_ctor_body()?;
            } else {
                self.skip_balanced(b'(', b')')?;
                self.skip_ws();
                if self.peek() != Some(b'{') {
                    return None;
                }
                self.skip_balanced(b'{', b'}')?;
            }
        }
        if ctor_seen {
            Some(())
        } else {
            None
        }
    }

    fn parse_function(&mut self) -> Option<()> {
        self.skip_ws();
        if self.peek() == Some(b'*') {
            return None;
        }
        if self.peek().is_some_and(is_ident_start) {
            let fn_name = self.read_ident_raw()?;
            if !is_valid_binding_ident(fn_name) {
                return None;
            }
            self.skip_ws();
        }
        if self.peek() != Some(b'(') {
            return None;
        }
        self.parse_params()?;
        self.skip_ws();
        if self.peek() != Some(b'{') {
            return None;
        }
        self.pos += 1;
        self.parse_ctor_body()
    }

    fn parse_params(&mut self) -> Option<()> {
        if self.peek() != Some(b'(') {
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        if self.peek() == Some(b')') {
            self.pos += 1;
            return Some(());
        }
        loop {
            self.skip_ws();
            if self.params.len() >= MAX_CTOR_PARAMS {
                return None;
            }
            if self.starts_with("...") || matches!(self.peek(), Some(b'{' | b'[')) {
                return None;
            }
            let name = self.read_ident_raw()?;
            if !is_valid_binding_ident(name) || name == "Math" {
                return None;
            }
            if self.params.iter().any(|&param| param == name) {
                return None;
            }
            self.params.push(name);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.peek() == Some(b')') {
                        return None;
                    }
                }
                Some(b')') => {
                    self.pos += 1;
                    return Some(());
                }
                _ => return None,
            }
        }
    }

    fn parse_ctor_body(&mut self) -> Option<()> {
        self.skip_ws();
        if matches!(self.peek(), Some(b'"' | b'\'')) {
            let quote = self.peek()?;
            let rest = &self.src[self.pos + 1..];
            if rest.starts_with("use strict") && rest.as_bytes().get(10) == Some(&quote) {
                self.pos += 12;
                self.skip_ws();
                if self.peek() != Some(b';') {
                    return None;
                }
                self.pos += 1;
            }
        }
        loop {
            self.skip_ws();
            if self.peek().is_none() {
                return None;
            }
            if self.peek() == Some(b'}') {
                self.pos += 1;
                break;
            }
            if self.fields.len() >= MAX_THIS_PROPS {
                return None;
            }
            let keyword = self.read_ident_raw()?;
            if keyword != "this" {
                return None;
            }
            self.skip_ws();
            if self.peek() != Some(b'.') {
                return None;
            }
            self.pos += 1;
            self.skip_ws();
            let key = self.read_ident_raw()?;
            if matches!(key, "__proto__" | "constructor" | "prototype") {
                return None;
            }
            if self
                .fields
                .iter()
                .any(|(existing, _)| existing.as_ref() == key)
            {
                return None;
            }
            self.skip_ws();
            if self.peek() != Some(b'=') || matches!(self.peek_at(1), Some(b'=' | b'>')) {
                return None;
            }
            self.pos += 1;
            let start = self.pos;
            let mut depth = 0usize;
            let end = loop {
                let byte = self.peek()?;
                match byte {
                    b'(' => {
                        depth += 1;
                        self.pos += 1;
                    }
                    b')' => {
                        if depth == 0 {
                            return None;
                        }
                        depth -= 1;
                        self.pos += 1;
                    }
                    b';' | b'{' | b'}' | b'\'' | b'"' | b'`' | b'#' => {
                        if depth != 0 || (byte != b';' && byte != b'}') {
                            return None;
                        }
                        break self.pos;
                    }
                    _ => self.pos += 1,
                }
            };
            let expr = self.src[start..end].trim();
            self.fields.push((Box::from(key), expr));
            match self.peek() {
                Some(b';') => self.pos += 1,
                Some(b'}') => {}
                _ => return None,
            }
        }
        if self.fields.is_empty() {
            None
        } else {
            Some(())
        }
    }

    fn skip_class_trivia(&mut self) -> Option<()> {
        loop {
            self.skip_ws();
            match self.peek() {
                Some(b';') => self.pos += 1,
                Some(b'/') if self.peek_at(1) == Some(b'/') => {
                    self.pos += 2;
                    while let Some(byte) = self.peek() {
                        self.pos += 1;
                        if byte == b'\n' || byte == b'\r' {
                            break;
                        }
                    }
                }
                Some(b'/') if self.peek_at(1) == Some(b'*') => {
                    self.pos += 2;
                    let mut closed = false;
                    while let Some(byte) = self.peek() {
                        if byte == b'*' && self.peek_at(1) == Some(b'/') {
                            self.pos += 2;
                            closed = true;
                            break;
                        }
                        self.pos += 1;
                    }
                    if !closed {
                        return None;
                    }
                }
                _ => return Some(()),
            }
        }
    }

    fn skip_string(&mut self, quote: u8) -> Option<()> {
        if self.peek() != Some(quote) {
            return None;
        }
        self.pos += 1;
        while let Some(byte) = self.peek() {
            if byte == b'\\' {
                self.pos += 1;
                self.peek()?;
                self.pos += 1;
                continue;
            }
            if byte == quote {
                self.pos += 1;
                return Some(());
            }
            if byte == b'\n' || byte == b'\r' {
                return None;
            }
            self.pos += 1;
        }
        None
    }

    fn skip_balanced(&mut self, open: u8, close: u8) -> Option<()> {
        let mut depth = 0usize;
        while let Some(byte) = self.peek() {
            if byte == b'\'' || byte == b'"' {
                self.skip_string(byte)?;
                continue;
            }
            if byte == b'/' {
                match self.peek_at(1) {
                    Some(b'/') => {
                        self.pos += 2;
                        while let Some(comment) = self.peek() {
                            self.pos += 1;
                            if comment == b'\n' || comment == b'\r' {
                                break;
                            }
                        }
                        continue;
                    }
                    Some(b'*') => {
                        self.pos += 2;
                        let mut closed = false;
                        while let Some(comment) = self.peek() {
                            if comment == b'*' && self.peek_at(1) == Some(b'/') {
                                self.pos += 2;
                                closed = true;
                                break;
                            }
                            self.pos += 1;
                        }
                        if !closed {
                            return None;
                        }
                        continue;
                    }
                    _ => return None,
                }
            }
            if byte == open {
                depth += 1;
                self.pos += 1;
                continue;
            }
            if byte == close {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
                self.pos += 1;
                if depth == 0 {
                    return Some(());
                }
                continue;
            }
            self.pos += 1;
        }
        None
    }
}

fn is_pure_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0c | 0x0b)
}

fn write_i32_ascii(value: i32, buffer: &mut [u8; 16]) -> u8 {
    let mut magnitude = value.unsigned_abs();
    let mut cursor = buffer.len();
    loop {
        cursor -= 1;
        buffer[cursor] = b'0' + (magnitude % 10) as u8;
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    if value < 0 {
        cursor -= 1;
        buffer[cursor] = b'-';
    }
    cursor as u8
}

fn fast_int_binary(op: V8BinaryOp, a: i32, b: i32) -> BoaValue {
    match op {
        V8BinaryOp::Add => a.checked_add(b).map_or_else(
            || BoaValue::from(f64::from(a) + f64::from(b)),
            BoaValue::from,
        ),
        V8BinaryOp::Sub => a.checked_sub(b).map_or_else(
            || BoaValue::from(f64::from(a) - f64::from(b)),
            BoaValue::from,
        ),
        V8BinaryOp::Mul => {
            if (a == 0 && b < 0) || (b == 0 && a < 0) {
                BoaValue::from(-0.0)
            } else {
                a.checked_mul(b).map_or_else(
                    || BoaValue::from(f64::from(a) * f64::from(b)),
                    BoaValue::from,
                )
            }
        }
        V8BinaryOp::Div => BoaValue::from(f64::from(a) / f64::from(b)),
        V8BinaryOp::Rem => {
            if b == 0 {
                BoaValue::from(f64::NAN)
            } else if a == i32::MIN && b == -1 {
                BoaValue::from(-0.0)
            } else {
                let rem = a % b;
                if rem == 0 && a < 0 {
                    BoaValue::from(-0.0)
                } else {
                    BoaValue::from(rem)
                }
            }
        }
        V8BinaryOp::BitAnd => BoaValue::from(a & b),
        V8BinaryOp::BitOr => BoaValue::from(a | b),
        V8BinaryOp::BitXor => BoaValue::from(a ^ b),
        V8BinaryOp::Shl => BoaValue::from(a.wrapping_shl((b as u32) & 31)),
        V8BinaryOp::Shr => BoaValue::from(a.wrapping_shr((b as u32) & 31)),
        V8BinaryOp::Ushr => {
            let shifted = (a as u32).wrapping_shr((b as u32) & 31);
            if shifted <= i32::MAX as u32 {
                BoaValue::from(shifted as i32)
            } else {
                BoaValue::from(f64::from(shifted))
            }
        }
    }
}

fn fast_float_binary(op: V8BinaryOp, a: f64, b: f64) -> BoaValue {
    match op {
        V8BinaryOp::Add => BoaValue::from(a + b),
        V8BinaryOp::Sub => BoaValue::from(a - b),
        V8BinaryOp::Mul => BoaValue::from(a * b),
        V8BinaryOp::Div => BoaValue::from(a / b),
        V8BinaryOp::Rem => BoaValue::from((a % b).copysign(a)),
        V8BinaryOp::BitAnd => BoaValue::from(f64_to_i32(a) & f64_to_i32(b)),
        V8BinaryOp::BitOr => BoaValue::from(f64_to_i32(a) | f64_to_i32(b)),
        V8BinaryOp::BitXor => BoaValue::from(f64_to_i32(a) ^ f64_to_i32(b)),
        V8BinaryOp::Shl => BoaValue::from(f64_to_i32(a).wrapping_shl((f64_to_i32(b) as u32) & 31)),
        V8BinaryOp::Shr => BoaValue::from(f64_to_i32(a).wrapping_shr((f64_to_i32(b) as u32) & 31)),
        V8BinaryOp::Ushr => {
            let shifted = (f64_to_i32(a) as u32).wrapping_shr((f64_to_i32(b) as u32) & 31);
            if shifted <= i32::MAX as u32 {
                BoaValue::from(shifted as i32)
            } else {
                BoaValue::from(f64::from(shifted))
            }
        }
    }
}

#[inline]
fn fast_binary_value(op: V8BinaryOp, left: &BoaValue, right: &BoaValue) -> Option<BoaValue> {
    match (left.variant(), right.variant()) {
        (JsVariant::Integer32(a), JsVariant::Integer32(b)) => Some(fast_int_binary(op, a, b)),
        (JsVariant::Integer32(a), JsVariant::Float64(b)) => {
            Some(fast_float_binary(op, f64::from(a), b))
        }
        (JsVariant::Float64(a), JsVariant::Integer32(b)) => {
            Some(fast_float_binary(op, a, f64::from(b)))
        }
        (JsVariant::Float64(a), JsVariant::Float64(b)) => Some(fast_float_binary(op, a, b)),
        (JsVariant::String(s), JsVariant::Integer32(n)) if op == V8BinaryOp::Add => {
            let mut buf = [0u8; 16];
            let start = write_i32_ascii(n, &mut buf);
            let digits = JsStr::latin1(&buf[start as usize..]);
            Some(BoaValue::from(JsString::concat(s.as_str(), digits)))
        }
        _ => None,
    }
}

#[inline]
fn fast_unary_value(op: V8UnaryOp, value: &BoaValue) -> Option<BoaValue> {
    match value.variant() {
        JsVariant::Integer32(a) => Some(match op {
            V8UnaryOp::Plus => BoaValue::from(a),
            V8UnaryOp::Neg => {
                if a == 0 {
                    BoaValue::from(-0.0)
                } else if a == i32::MIN {
                    BoaValue::from(2147483648.0f64)
                } else {
                    BoaValue::from(-a)
                }
            }
            V8UnaryOp::BitNot => BoaValue::from(!a),
        }),
        JsVariant::Float64(a) => Some(match op {
            V8UnaryOp::Plus => BoaValue::from(a),
            V8UnaryOp::Neg => BoaValue::from(-a),
            V8UnaryOp::BitNot => BoaValue::from(!f64_to_i32(a)),
        }),
        _ => None,
    }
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
    if let Some(result) = fast_unary_value(op, value) {
        return Ok(result);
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
    if let Some(result) = fast_binary_value(op, left, right) {
        return Ok(result);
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

enum ConcatPart {
    String(JsString),
    Int { buf: [u8; 16], start: u8 },
}

fn exec_concat_many(
    regs: &[BoaValue],
    parts: &[u8],
    ctx: &mut Context,
    side_effect_ran: bool,
) -> Result<BoaValue, V8PlanExec> {
    let mut storage: [ConcatPart; MAX_CONCAT_PARTS] = std::array::from_fn(|_| ConcatPart::Int {
        buf: [0; 16],
        start: 0,
    });
    for (slot, &reg) in parts.iter().enumerate() {
        let value = &regs[reg as usize];
        if !side_effect_ran && !is_plan_primitive(value) {
            return Err(V8PlanExec::Bail);
        }
        storage[slot] = match value.variant() {
            JsVariant::String(s) => ConcatPart::String(s),
            JsVariant::Integer32(n) => {
                let mut buf = [0u8; 16];
                let start = write_i32_ascii(n, &mut buf);
                ConcatPart::Int { buf, start }
            }
            _ => ConcatPart::String(template_to_string(value, ctx, side_effect_ran)?),
        };
    }
    let mut slices = [JsStr::EMPTY; MAX_CONCAT_PARTS];
    for (slot, part) in storage.iter().enumerate().take(parts.len()) {
        slices[slot] = match part {
            ConcatPart::String(s) => s.as_str(),
            ConcatPart::Int { buf, start } => JsStr::latin1(&buf[*start as usize..]),
        };
    }
    let joined = JsString::concat_array(&slices[..parts.len()]);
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

fn exec_math_imul(
    left: &BoaValue,
    right: &BoaValue,
    ctx: &mut Context,
    side_effect_ran: bool,
) -> Result<BoaValue, V8PlanExec> {
    if !side_effect_ran && (!is_plan_primitive(left) || !is_plan_primitive(right)) {
        return Err(V8PlanExec::Bail);
    }
    match (left.variant(), right.variant()) {
        (JsVariant::Integer32(a), JsVariant::Integer32(b)) => {
            return Ok(BoaValue::from(a.wrapping_mul(b)));
        }
        (JsVariant::Integer32(a), JsVariant::Float64(b)) => {
            return Ok(BoaValue::from(a.wrapping_mul(f64_to_i32(b))));
        }
        (JsVariant::Float64(a), JsVariant::Integer32(b)) => {
            return Ok(BoaValue::from(f64_to_i32(a).wrapping_mul(b)));
        }
        (JsVariant::Float64(a), JsVariant::Float64(b)) => {
            return Ok(BoaValue::from(f64_to_i32(a).wrapping_mul(f64_to_i32(b))));
        }
        _ => {}
    }
    let left_num = left.to_number(ctx).map_err(V8PlanExec::Throw)?;
    let right_num = right.to_number(ctx).map_err(V8PlanExec::Throw)?;
    Ok(BoaValue::from(
        f64_to_i32(left_num).wrapping_mul(f64_to_i32(right_num)),
    ))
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
        || plan.obj_prop_keys.len() != plan.obj_props.len()
        || plan.str_lit_js.len() != plan.str_lits.len()
        || plan
            .brand_method
            .as_ref()
            .is_some_and(|name| name.is_empty())
    {
        return false;
    }
    let regs = plan.reg_count;
    let mut seen_call = false;
    let mut seen_return = false;
    let mut seen_this = plan.brand_method.is_some();
    let mut seen_set_this = false;
    let mut seen_set_dyn = false;
    for op in &plan.ops {
        if seen_return {
            return false;
        }
        if seen_set_dyn && !matches!(op, V8PlanOp::Return { .. } | V8PlanOp::ReturnUndefined) {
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
            V8PlanOp::LoadBool { dst, .. }
            | V8PlanOp::LoadNull { dst }
            | V8PlanOp::LoadUndefined { dst } => {
                if dst >= regs {
                    return false;
                }
            }
            V8PlanOp::LoadArg { dst, arg } => {
                if dst >= regs || arg >= plan.param_count {
                    return false;
                }
            }
            V8PlanOp::LoadArgLen { dst, arg } => {
                if seen_call || dst >= regs || arg >= plan.param_count {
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
            V8PlanOp::LoadDynProp { dst, obj, key } => {
                if seen_call || dst >= regs || obj >= regs || key >= regs {
                    return false;
                }
            }
            V8PlanOp::SetDynProp { obj, key, val } => {
                if seen_call
                    || seen_set_this
                    || seen_set_dyn
                    || plan.has_call_param
                    || plan.has_this_write
                    || obj >= regs
                    || key >= regs
                    || val >= regs
                {
                    return false;
                }
                seen_set_dyn = true;
            }
            V8PlanOp::ToStringPrim { dst, src } => {
                if seen_call || !plan.uses_string_ctor || dst >= regs || src >= regs {
                    return false;
                }
            }
            V8PlanOp::LogicalOrStr { dst, src, lit } => {
                if seen_call
                    || dst >= regs
                    || src >= regs
                    || usize::from(lit) >= plan.str_lits.len()
                {
                    return false;
                }
            }
            V8PlanOp::SelectUndef {
                dst,
                cond,
                when_undef,
                otherwise,
            } => {
                if seen_call
                    || dst >= regs
                    || cond >= regs
                    || when_undef >= regs
                    || otherwise >= regs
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
            V8PlanOp::MathImul { dst, lhs, rhs } => {
                if !plan.uses_math_imul || dst >= regs || lhs >= regs || rhs >= regs {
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
            V8PlanOp::ConcatMany { dst, parts, len } => {
                if dst >= regs || !(2..=6).contains(&len) {
                    return false;
                }
                for &part in &parts[..usize::from(len)] {
                    if part >= regs {
                        return false;
                    }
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
    if plan.has_call_param && plan.uses_math_imul {
        return false;
    }
    if plan.is_pure_num
        && (plan.has_call_param
            || plan.uses_str_slice
            || plan.uses_string_ctor
            || plan.brand_method.is_some()
            || !plan.ops.iter().all(plan_op_is_pure_num))
    {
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
    uses_math_imul: bool,
    uses_string_ctor: bool,
    has_call_param: bool,
    brand_method: Option<Box<str>>,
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
            uses_math_imul: false,
            uses_string_ctor: false,
            has_call_param: false,
            brand_method: None,
            returned: false,
            depth: 0,
        }
    }

    fn into_plan(self) -> Option<V8ScalarPlan> {
        let param_count = u8::try_from(self.params.len()).ok()?;
        let is_pure_num = !self.has_call_param
            && !self.uses_str_slice
            && !self.uses_string_ctor
            && self.brand_method.is_none()
            && self.ops.iter().all(plan_op_is_pure_num);
        let obj_prop_keys = self
            .obj_props
            .iter()
            .map(|prop| PropertyKey::from(JsString::from(prop.as_ref())))
            .collect();
        let str_lit_js = self
            .str_lits
            .iter()
            .map(|lit| JsString::from(lit.as_ref()))
            .collect();
        Some(V8ScalarPlan {
            param_count,
            reg_count: self.regs.reg_count(),
            uses_this: self.uses_this,
            has_this_write: self.has_this_write,
            uses_str_slice: self.uses_str_slice,
            uses_math_imul: self.uses_math_imul,
            uses_string_ctor: self.uses_string_ctor,
            has_call_param: self.has_call_param,
            is_pure_num,
            brand_method: self.brand_method,
            this_props: self.this_props,
            obj_props: self.obj_props,
            obj_prop_keys,
            str_lits: self.str_lits,
            str_lit_js,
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
            "this" => self.parse_this_stmt(),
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

    fn parse_this_stmt(&mut self) -> Option<()> {
        if self.is_arrow {
            return None;
        }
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
        match self.peek() {
            Some(b'[') => self.parse_this_dyn_write(prop),
            Some(b'=') if !matches!(self.peek_at(1), Some(b'=' | b'>')) => {
                self.parse_this_write(prop)
            }
            Some(b'(') => self.parse_this_brand_call(prop),
            _ => None,
        }
    }

    fn parse_this_brand_call(&mut self, prop: &str) -> Option<()> {
        let is_first = self.ops.is_empty()
            && self.brand_method.is_none()
            && self.stmt_count == 1
            && !self.returned;
        if !is_first || !is_valid_binding_ident(prop) || prop == "constructor" {
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        if self.peek() != Some(b')') {
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        if self.peek() != Some(b';') {
            return None;
        }
        self.pos += 1;
        self.brand_method = Some(Box::from(prop));
        self.uses_this = true;
        Some(())
    }

    fn parse_this_write(&mut self, prop: &str) -> Option<()> {
        self.uses_this = true;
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

    fn parse_this_dyn_write(&mut self, prop: &str) -> Option<()> {
        if self.peek() != Some(b'[') {
            return None;
        }
        self.pos += 1;
        let prop_idx = self.intern_this_prop(prop)?;
        let obj = self.alloc_reg()?;
        self.uses_this = true;
        self.emit(V8PlanOp::LoadThisProp {
            dst: obj,
            prop: prop_idx,
        })?;
        let key = self.parse_expr()?;
        self.skip_ws();
        if self.peek() != Some(b']') {
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        if self.peek() != Some(b'=') || matches!(self.peek_at(1), Some(b'=' | b'>')) {
            return None;
        }
        self.pos += 1;
        let val = self.parse_expr()?;
        self.skip_ws();
        if self.peek() != Some(b';') {
            return None;
        }
        self.pos += 1;
        self.emit(V8PlanOp::SetDynProp { obj, key, val })?;
        self.release_reg(obj);
        self.release_reg(key);
        self.release_reg(val);
        Some(())
    }

    fn parse_expr(&mut self) -> Option<u8> {
        let cond = self.parse_logical_or()?;
        let save = self.pos;
        self.skip_ws();
        if !self.starts_with("===") {
            self.pos = save;
            return Some(cond);
        }
        if self.is_shadowed("undefined") {
            return None;
        }
        self.pos += 3;
        self.skip_ws();
        if !self.starts_keyword("undefined") {
            return None;
        }
        self.pos += "undefined".len();
        self.skip_ws();
        if self.peek() != Some(b'?') {
            return None;
        }
        self.pos += 1;
        let when_undef = self.parse_pure_atom()?;
        self.skip_ws();
        if self.peek() != Some(b':') {
            return None;
        }
        self.pos += 1;
        let otherwise = self.parse_pure_atom()?;
        self.emit(V8PlanOp::SelectUndef {
            dst: cond,
            cond,
            when_undef,
            otherwise,
        })?;
        self.release_reg(when_undef);
        self.release_reg(otherwise);
        Some(cond)
    }

    fn parse_logical_or(&mut self) -> Option<u8> {
        let lhs = self.parse_binary(0)?;
        loop {
            let save = self.pos;
            self.skip_ws();
            if !self.starts_with("||") {
                self.pos = save;
                break;
            }
            self.pos += 2;
            self.skip_ws();
            if !matches!(self.peek(), Some(b'"' | b'\'')) {
                return None;
            }
            let text = self.parse_quoted_string()?;
            let lit = self.add_str_lit(&text)?;
            self.emit(V8PlanOp::LogicalOrStr {
                dst: lhs,
                src: lhs,
                lit,
            })?;
        }
        Some(lhs)
    }

    fn parse_pure_atom(&mut self) -> Option<u8> {
        self.skip_ws();
        let byte = self.peek()?;
        if matches!(byte, b'"' | b'\'') {
            let text = self.parse_quoted_string()?;
            let lit = self.add_str_lit(&text)?;
            let dst = self.alloc_reg()?;
            self.emit(V8PlanOp::LoadStr { dst, lit })?;
            return Some(dst);
        }
        if byte.is_ascii_digit() {
            let value = self.parse_number()?;
            let lit = self.add_num_lit(value)?;
            let dst = self.alloc_reg()?;
            self.emit(V8PlanOp::LoadNum { dst, lit })?;
            return Some(dst);
        }
        if !is_ident_start(byte) {
            return None;
        }
        let ident = self.read_ident_raw()?;
        match ident {
            "true" | "false" => {
                let dst = self.alloc_reg()?;
                self.emit(V8PlanOp::LoadBool {
                    dst,
                    val: ident == "true",
                })?;
                Some(dst)
            }
            "null" => {
                let dst = self.alloc_reg()?;
                self.emit(V8PlanOp::LoadNull { dst })?;
                Some(dst)
            }
            "undefined" if !self.is_shadowed("undefined") => {
                let dst = self.alloc_reg()?;
                self.emit(V8PlanOp::LoadUndefined { dst })?;
                Some(dst)
            }
            _ => self.parse_pure_atom_ident(ident),
        }
    }

    fn parse_pure_atom_ident(&mut self, ident: &str) -> Option<u8> {
        if let Some((_, local_reg)) = self.locals.iter().find(|(name, _)| *name == ident) {
            let src = *local_reg;
            let dst = self.alloc_reg()?;
            self.emit(V8PlanOp::LoadReg { dst, src })?;
            return Some(dst);
        }
        let param_idx = self.params.iter().position(|&param| param == ident)?;
        let dst = self.alloc_reg()?;
        self.emit(V8PlanOp::LoadArg {
            dst,
            arg: param_idx as u8,
        })?;
        Some(dst)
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
        let ops_before = self.ops.len();
        let (reg, mut simple_ident) = self.parse_primary()?;
        loop {
            let save = self.pos;
            self.skip_ws();
            if self.peek() == Some(b'[') {
                if simple_ident {
                    return None;
                }
                self.pos += 1;
                let key = self.parse_expr()?;
                self.skip_ws();
                if self.peek() != Some(b']') {
                    return None;
                }
                self.pos += 1;
                self.emit(V8PlanOp::LoadDynProp {
                    dst: reg,
                    obj: reg,
                    key,
                })?;
                self.release_reg(key);
                simple_ident = false;
                continue;
            }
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
                if self.ops.len() == ops_before + 1 {
                    if let Some(V8PlanOp::LoadArg { dst, arg }) = self.ops.last() {
                        let (dst, arg) = (*dst, *arg);
                        if dst == reg {
                            self.ops.pop();
                            self.emit(V8PlanOp::LoadArgLen { dst: reg, arg })?;
                            simple_ident = false;
                            continue;
                        }
                    }
                }
                self.emit(V8PlanOp::LoadLength { dst: reg, src: reg })?;
                simple_ident = false;
                continue;
            }
            if prop == "__proto__" {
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
                    "Math" if !self.is_shadowed("Math") => self.parse_math_imul(),
                    "String" if !self.is_shadowed("String") => self.parse_string_prim(),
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

    fn is_shadowed(&self, ident: &str) -> bool {
        self.params.iter().any(|&param| param == ident)
            || self.locals.iter().any(|(local, _)| *local == ident)
    }

    fn parse_string_prim(&mut self) -> Option<(u8, bool)> {
        self.skip_ws();
        if self.peek() != Some(b'(') {
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        if self.peek() == Some(b')') {
            return None;
        }
        let src = self.parse_expr()?;
        self.skip_ws();
        if self.peek() != Some(b')') {
            return None;
        }
        self.pos += 1;
        let dst = self.alloc_reg()?;
        self.emit(V8PlanOp::ToStringPrim { dst, src })?;
        self.release_reg(src);
        self.uses_string_ctor = true;
        Some((dst, false))
    }

    fn parse_math_imul(&mut self) -> Option<(u8, bool)> {
        self.skip_ws();
        if self.peek() != Some(b'.') {
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        if self.read_ident_raw()? != "imul" {
            return None;
        }
        self.skip_ws();
        if self.peek() != Some(b'(') {
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        if self.peek() == Some(b')') {
            return None;
        }
        let lhs = self.parse_expr()?;
        self.skip_ws();
        if self.peek() != Some(b',') {
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        if self.peek() == Some(b')') {
            return None;
        }
        let rhs = self.parse_expr()?;
        self.skip_ws();
        if self.peek() != Some(b')') {
            return None;
        }
        self.pos += 1;
        let dst = self.alloc_reg()?;
        self.emit(V8PlanOp::MathImul { dst, lhs, rhs })?;
        self.release_reg(lhs);
        self.release_reg(rhs);
        self.uses_math_imul = true;
        Some((dst, false))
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

    fn template_may_call_param(&self) -> bool {
        let rest = self.src[self.pos..].as_bytes();
        self.params.iter().any(|&param| {
            let name = param.as_bytes();
            let mut idx = 0;
            while idx + name.len() <= rest.len() {
                if &rest[idx..idx + name.len()] == name {
                    let mut after = idx + name.len();
                    while matches!(rest.get(after), Some(b' ' | b'\t' | b'\n' | b'\r' | 0x0c)) {
                        after += 1;
                    }
                    if rest.get(after) == Some(&b'(') {
                        return true;
                    }
                }
                idx += 1;
            }
            false
        })
    }

    fn emit_concat_many_parts(&mut self, parts: &[u8]) -> Option<u8> {
        let first = parts[0];
        let result = if (self.regs.pinned & (1u16 << first)) == 0 {
            first
        } else {
            self.alloc_reg()?
        };
        let mut chunk = [0u8; MAX_CONCAT_PARTS];
        chunk[0] = first;
        let mut chunk_len = 1usize;
        for &reg in &parts[1..] {
            if chunk_len == MAX_CONCAT_PARTS {
                self.emit(V8PlanOp::ConcatMany {
                    dst: result,
                    parts: chunk,
                    len: chunk_len as u8,
                })?;
                for &part in &chunk[1..chunk_len] {
                    self.release_reg(part);
                }
                chunk = [0u8; MAX_CONCAT_PARTS];
                chunk[0] = result;
                chunk_len = 1;
            }
            chunk[chunk_len] = reg;
            chunk_len += 1;
        }
        if chunk_len >= 2 {
            self.emit(V8PlanOp::ConcatMany {
                dst: result,
                parts: chunk,
                len: chunk_len as u8,
            })?;
            for &part in &chunk[1..chunk_len] {
                self.release_reg(part);
            }
        }
        Some(result)
    }

    fn parse_template(&mut self) -> Option<u8> {
        if self.has_call_param || self.template_may_call_param() {
            return self.parse_template_streaming();
        }
        self.pos += 1;
        let mut parts: Vec<u8> = Vec::new();
        let mut chunk = String::new();
        let mut has_substitution = false;
        loop {
            let byte = self.peek()?;
            if byte == b'`' {
                self.pos += 1;
                break;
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
                has_substitution = true;
                if !chunk.is_empty() {
                    let lit = self.add_str_lit(&chunk)?;
                    chunk.clear();
                    let lit_reg = self.alloc_reg()?;
                    self.emit(V8PlanOp::LoadStr { dst: lit_reg, lit })?;
                    parts.push(lit_reg);
                }
                self.pos += 2;
                let expr_reg = self.parse_expr()?;
                self.skip_ws();
                if self.peek() != Some(b'}') {
                    return None;
                }
                self.pos += 1;
                parts.push(expr_reg);
                continue;
            }
            if byte == b'\n' || byte == b'\r' {
                return None;
            }
            let ch = self.src[self.pos..].chars().next()?;
            self.pos += ch.len_utf8();
            chunk.push(ch);
        }
        if !chunk.is_empty() {
            let lit = self.add_str_lit(&chunk)?;
            let lit_reg = self.alloc_reg()?;
            self.emit(V8PlanOp::LoadStr { dst: lit_reg, lit })?;
            parts.push(lit_reg);
        }
        if parts.is_empty() {
            let lit = self.add_str_lit("")?;
            let dst = self.alloc_reg()?;
            self.emit(V8PlanOp::LoadStr { dst, lit })?;
            return Some(dst);
        }
        if !has_substitution {
            return Some(parts[0]);
        }
        if parts.len() == 1 {
            let empty_lit = self.add_str_lit("")?;
            let empty_reg = self.alloc_reg()?;
            self.emit(V8PlanOp::LoadStr {
                dst: empty_reg,
                lit: empty_lit,
            })?;
            let expr_reg = parts[0];
            self.emit(V8PlanOp::Concat {
                dst: empty_reg,
                lhs: empty_reg,
                rhs: expr_reg,
            })?;
            self.release_reg(expr_reg);
            return Some(empty_reg);
        }
        self.emit_concat_many_parts(&parts)
    }

    fn parse_template_streaming(&mut self) -> Option<u8> {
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
        math_imul_pristine: bool,
        string_ctor_pristine: bool,
        brand_pristine: bool,
        proxy_props: Vec<(JsObject, String, BoaValue)>,
        proxy_writes: Vec<(String, BoaValue)>,
        proxy_write_ok: bool,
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
                math_imul_pristine: true,
                string_ctor_pristine: true,
                brand_pristine: true,
                proxy_props: Vec::new(),
                proxy_writes: Vec::new(),
                proxy_write_ok: true,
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

        fn with_math_imul_pristine(mut self, pristine: bool) -> Self {
            self.math_imul_pristine = pristine;
            self
        }

        fn with_string_ctor_pristine(mut self, pristine: bool) -> Self {
            self.string_ctor_pristine = pristine;
            self
        }

        fn with_brand_pristine(mut self, pristine: bool) -> Self {
            self.brand_pristine = pristine;
            self
        }

        fn with_proxy_write_ok(mut self, ok: bool) -> Self {
            self.proxy_write_ok = ok;
            self
        }

        fn add_proxy_prop(mut self, obj: &JsObject, name: &str, value: BoaValue) -> Self {
            self.proxy_props
                .push((obj.clone(), name.to_string(), value));
            self
        }

        fn proxy_prop(&self, obj: &JsObject, name: &str) -> Option<BoaValue> {
            self.proxy_props
                .iter()
                .find(|(candidate, key, _)| JsObject::equals(candidate, obj) && key == name)
                .map(|(_, _, value)| value.clone())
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

        fn math_imul_pristine(&self) -> bool {
            self.math_imul_pristine
        }

        fn read_proxy_prop(
            &mut self,
            obj: &JsObject,
            _prop_idx: usize,
            prop_name: &str,
            _ctx: &mut Context,
        ) -> Option<BoaValue> {
            if !self.is_host_proxy(obj) {
                return None;
            }
            Some(
                self.proxy_prop(obj, prop_name)
                    .unwrap_or_else(BoaValue::undefined),
            )
        }

        fn read_proxy_dyn_prop(
            &mut self,
            obj: &JsObject,
            key: &JsString,
            _ctx: &mut Context,
        ) -> Option<BoaValue> {
            if !self.is_host_proxy(obj) {
                return None;
            }
            let name = key.to_std_string_lossy();
            Some(
                self.proxy_prop(obj, &name)
                    .unwrap_or_else(BoaValue::undefined),
            )
        }

        fn write_proxy_dyn_prop(
            &mut self,
            obj: &JsObject,
            key: &JsString,
            val: BoaValue,
            _ctx: &mut Context,
        ) -> bool {
            if !self.proxy_write_ok || !self.is_host_proxy(obj) {
                return false;
            }
            let name = key.to_std_string_lossy();
            match self
                .proxy_props
                .iter_mut()
                .find(|(candidate, key, _)| JsObject::equals(candidate, obj) && key == &name)
            {
                Some((_, _, slot)) => *slot = val.clone(),
                None => self
                    .proxy_props
                    .push((obj.clone(), name.clone(), val.clone())),
            }
            self.proxy_writes.push((name, val));
            true
        }

        fn string_ctor_pristine(&self) -> bool {
            self.string_ctor_pristine
        }

        fn brand_pristine(&self) -> bool {
            self.brand_pristine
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
            V8PlanExec::Throw(error) => panic!("expected value, got throw: {error}"),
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

    fn js_number_literal(value: f64) -> String {
        if value.is_nan() {
            "NaN".to_string()
        } else if value == f64::INFINITY {
            "Infinity".to_string()
        } else if value == f64::NEG_INFINITY {
            "-Infinity".to_string()
        } else {
            format!("{value:?}")
        }
    }

    fn assert_number_bits(actual: f64, expected: f64, label: &str) {
        if expected.is_nan() {
            assert!(actual.is_nan(), "{label}: expected NaN, got {actual}");
        } else {
            assert_eq!(
                actual.to_bits(),
                expected.to_bits(),
                "{label}: expected {expected:?}, got {actual:?}"
            );
        }
    }

    fn assert_exec_matches_eval(src: &str, args: &[BoaValue], script: &str, ctx: &mut Context) {
        let mut host = MockHost::new(&[]);
        let actual = num_of(run(src, args, &mut host, ctx));
        let expected = eval(ctx, script)
            .as_number()
            .unwrap_or_else(|| panic!("expected number for: {script}"));
        assert_number_bits(actual, expected, src);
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
    fn f64_to_i32_matches_boa_toint32() {
        let mut ctx = Context::default();
        let cases = [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            0.0,
            -0.0,
            1.0,
            -1.0,
            1.9,
            -1.9,
            2147483647.0,
            2147483647.9,
            2147483648.0,
            2147483648.5,
            -2147483647.9,
            -2147483648.0,
            -2147483648.5,
            -2147483648.9,
            -2147483649.0,
            4294967295.0,
            4294967295.9,
            4294967296.0,
            4294967297.0,
            -4294967296.0,
            -4294967296.5,
            9007199254740991.0,
            -9007199254740991.0,
            1e20,
            -1e20,
        ];
        for value in cases {
            let script = format!("({}) | 0", js_number_literal(value));
            let expected = eval(&mut ctx, &script)
                .as_i32()
                .unwrap_or_else(|| panic!("expected int32 for {script}"));
            assert_eq!(f64_to_i32(value), expected, "value {value}");
        }
    }

    #[test]
    fn register_slice_dispatch_handles_small_and_large_plans() {
        let mut ctx = Context::default();
        let mut host = MockHost::new(&[]);

        let small_pure = compile("f(a, b) { return (a + b) | 0; }");
        assert!(small_pure.is_pure_num);
        assert!(small_pure.reg_count as usize <= SMALL_REGS);
        let large_pure = compile(
            "f(a) { const x0 = a + 0; const x1 = a + 1; const x2 = a + 2; const x3 = a + 3; const x4 = a + 4; const x5 = a + 5; const x6 = a + 6; const x7 = a + 7; return x0 + x1 + x2 + x3 + x4 + x5 + x6 + x7; }",
        );
        assert!(large_pure.is_pure_num);
        assert!(large_pure.reg_count as usize > SMALL_REGS);
        assert!(large_pure.reg_count as usize <= MAX_REGS);

        let mut this_vals = [0.0f64; MAX_THIS_PROPS];
        let (val, mask) = exec_v8_pure_num_plan(
            &small_pure,
            &[BoaValue::from(2), BoaValue::from(3)],
            &mut this_vals,
            0,
            true,
        )
        .expect("small pure plan");
        assert_eq!(mask, 0);
        assert_eq!(val.as_number(), Some(5.0));

        let mut this_vals = [0.0f64; MAX_THIS_PROPS];
        let (val, mask) =
            exec_v8_pure_num_plan(&large_pure, &[BoaValue::from(10)], &mut this_vals, 0, true)
                .expect("large pure plan");
        assert_eq!(mask, 0);
        assert_eq!(val.as_number(), Some(108.0));

        let small_concat =
            compile("echoLong(prefix, text, suffix) { return `${prefix}|${text}|${suffix}`; }");
        assert!(small_concat.reg_count as usize <= SMALL_REGS);
        assert_eq!(
            str_of(exec_plan(
                &small_concat,
                &[str_val("left"), str_val("middle"), str_val("right")],
                &mut host,
                &mut ctx,
            )),
            "left|middle|right"
        );

        let large_concat = compile(
            "f(a) { const x0 = a + 0; const x1 = a + 1; const x2 = a + 2; const x3 = a + 3; const x4 = a + 4; const x5 = a + 5; const x6 = a + 6; const x7 = a + 7; return `${x0}${x1}${x2}${x3}${x4}${x5}${x6}${x7}`; }",
        );
        assert!(large_concat.reg_count as usize > SMALL_REGS);
        assert!(large_concat.reg_count as usize <= MAX_REGS);
        assert_eq!(
            str_of(exec_plan(
                &large_concat,
                &[BoaValue::from(10)],
                &mut host,
                &mut ctx,
            )),
            "1011121314151617"
        );

        let small_call = compile("f(cb, a) { return cb(a, 1) | 0; }");
        assert!(small_call.reg_count as usize <= SMALL_REGS);
        let cb_add = eval(&mut ctx, "(function(a, b) { return a + b; })");
        assert_eq!(
            num_of(exec_plan(
                &small_call,
                &[cb_add.clone(), BoaValue::from(4)],
                &mut host,
                &mut ctx,
            )),
            5.0
        );

        let large_call = compile(
            "f(a, cb) { const x0 = a + 0; const x1 = a + 1; const x2 = a + 2; const x3 = a + 3; const x4 = a + 4; const x5 = a + 5; const x6 = a + 6; const x7 = a + 7; return cb(a, x0) + x0; }",
        );
        assert!(large_call.reg_count as usize > SMALL_REGS);
        assert!(large_call.reg_count as usize <= MAX_REGS);
        assert_eq!(
            num_of(exec_plan(
                &large_call,
                &[BoaValue::from(10), cb_add],
                &mut host,
                &mut ctx,
            )),
            30.0
        );
    }

    #[test]
    fn math_imul_matches_boa_and_bails_when_impure() {
        let mut ctx = Context::default();
        let plan = compile("mix(a, b) { return (Math.imul(a, 7) + b) | 0; }");
        assert!(plan.uses_math_imul);
        assert!(!plan.has_call_param);
        assert!(plan
            .ops
            .iter()
            .any(|op| matches!(op, V8PlanOp::MathImul { .. })));

        let mut host = MockHost::new(&[]);
        let cases: &[(&[BoaValue], &str)] = &[
            (
                &[BoaValue::from(7_i32), BoaValue::from(6_i32)],
                "(function(a, b) { return (Math.imul(a, 7) + b) | 0; })(7, 6)",
            ),
            (
                &[BoaValue::from(0x7fff_ffff_i32), BoaValue::from(3_i32)],
                "(function(a, b) { return (Math.imul(a, 7) + b) | 0; })(2147483647, 3)",
            ),
            (
                &[BoaValue::from(-5_i32), BoaValue::from(-9_i32)],
                "(function(a, b) { return (Math.imul(a, 7) + b) | 0; })(-5, -9)",
            ),
            (
                &[BoaValue::from(i32::MIN), BoaValue::from(1_i32)],
                "(function(a, b) { return (Math.imul(a, 7) + b) | 0; })(-2147483648, 1)",
            ),
            (
                &[BoaValue::from(1.5f64), BoaValue::from(-2_i32)],
                "(function(a, b) { return (Math.imul(a, 7) + b) | 0; })(1.5, -2)",
            ),
            (
                &[BoaValue::from(f64::NAN), BoaValue::from(5_i32)],
                "(function(a, b) { return (Math.imul(a, 7) + b) | 0; })(NaN, 5)",
            ),
        ];
        for &(args, script) in cases {
            let actual = num_of(exec_plan(&plan, args, &mut host, &mut ctx));
            let expected = eval(&mut ctx, script).as_number().expect("number");
            assert_number_bits(actual, expected, script);
        }

        let direct = compile("f(a, b) { return Math.imul(a, b); }");
        assert!(direct.uses_math_imul);
        let direct_cases = [
            (0x7fff_ffff_i32, 3_i32, 2147483645.0f64),
            (i32::MAX, 4, -4.0),
            (i32::MIN, -1, -2147483648.0),
            (-5, -9, 45.0),
        ];
        for (a, b, expected) in direct_cases {
            let actual = num_of(exec_plan(
                &direct,
                &[BoaValue::from(a), BoaValue::from(b)],
                &mut host,
                &mut ctx,
            ));
            assert_number_bits(actual, expected, "direct imul");
        }

        let bail_plan = compile("f(s) { this.x = Math.imul(s, 7); return 0; }");
        let mut dirty_host =
            MockHost::new(&[("x", BoaValue::from(0))]).with_math_imul_pristine(false);
        let outcome = exec_plan(&bail_plan, &[BoaValue::from(3)], &mut dirty_host, &mut ctx);
        assert!(matches!(outcome, V8PlanExec::Bail));
        assert!(dirty_host.writes.is_empty());
        assert_eq!(dirty_host.prop("x").and_then(|v| v.as_number()), Some(0.0));

        let mut clean_host = MockHost::new(&[("x", BoaValue::from(0))]);
        assert_eq!(
            num_of(exec_plan(
                &bail_plan,
                &[BoaValue::from(3)],
                &mut clean_host,
                &mut ctx
            )),
            0.0
        );
        assert_eq!(clean_host.prop("x").and_then(|v| v.as_number()), Some(21.0));

        let shadow_param = compile("(Math) => Math");
        assert!(!shadow_param.uses_math_imul);
        assert!(!shadow_param
            .ops
            .iter()
            .any(|op| matches!(op, V8PlanOp::MathImul { .. })));
        let mut host = MockHost::new(&[]);
        assert_eq!(
            num_of(exec_plan(
                &shadow_param,
                &[BoaValue::from(42)],
                &mut host,
                &mut ctx
            )),
            42.0
        );
        let shadow_local = compile("f() { const Math = 5; return Math; }");
        assert!(!shadow_local.uses_math_imul);
        assert_eq!(
            num_of(exec_plan(&shadow_local, &[], &mut host, &mut ctx)),
            5.0
        );
    }

    #[test]
    fn math_imul_rejects_malformed_or_shadowed_calls() {
        for source in [
            "f(a) { return Math.imul(a); }",
            "f(a, b, c) { return Math.imul(a, b, c); }",
            "f(a, b) { return Math.imul(a,); }",
            "f(a, b) { return Math.max(a, b); }",
            "(Math) => Math.imul(1, 2)",
            "f(Math) { return Math.imul(1, 2); }",
            "f() { const Math = 1; return Math.imul(1, 2); }",
            "f(a, b, cb) { const r = cb(); return Math.imul(a, b) + r; }",
            "f(a, b, cb) { const r = Math.imul(a, b); const out = cb(); return out + r; }",
        ] {
            assert_no_plan(source);
        }
    }

    #[test]
    fn arithmetic_fast_paths_match_boa() {
        let mut ctx = Context::default();
        let mut host = MockHost::new(&[]);

        assert_exec_matches_eval(
            "f(a, b) { return a + b; }",
            &[BoaValue::from(i32::MAX), BoaValue::from(1)],
            "2147483647 + 1",
            &mut ctx,
        );
        assert_exec_matches_eval(
            "f(a, b) { return a - b; }",
            &[BoaValue::from(i32::MIN), BoaValue::from(1)],
            "(-2147483648) - 1",
            &mut ctx,
        );
        assert_exec_matches_eval(
            "f(a, b) { return a * b; }",
            &[BoaValue::from(i32::MIN), BoaValue::from(-1)],
            "(-2147483648) * -1",
            &mut ctx,
        );
        assert_exec_matches_eval(
            "f(a, b) { return a % b; }",
            &[BoaValue::from(1), BoaValue::from(0)],
            "1 % 0",
            &mut ctx,
        );
        assert_exec_matches_eval(
            "f(a, b) { return a * b; }",
            &[BoaValue::from(0), BoaValue::from(-1)],
            "0 * -1",
            &mut ctx,
        );
        assert_exec_matches_eval(
            "f(a, b) { return a * b; }",
            &[BoaValue::from(-0.0f64), BoaValue::from(1)],
            "-0.0 * 1",
            &mut ctx,
        );
        assert_exec_matches_eval(
            "f(a, b) { return a % b; }",
            &[BoaValue::from(-4), BoaValue::from(2)],
            "-4 % 2",
            &mut ctx,
        );
        assert_exec_matches_eval(
            "f(a, b) { return a % b; }",
            &[BoaValue::from(-4.5f64), BoaValue::from(2)],
            "-4.5 % 2",
            &mut ctx,
        );
        assert_exec_matches_eval("f(a) { return -a; }", &[BoaValue::from(0)], "-0", &mut ctx);
        assert_exec_matches_eval(
            "f(a, b) { return a >>> b; }",
            &[BoaValue::from(-1), BoaValue::from(0)],
            "-1 >>> 0",
            &mut ctx,
        );
        assert_exec_matches_eval(
            "f(a, b) { return a >>> b; }",
            &[BoaValue::from(-1), BoaValue::from(1)],
            "-1 >>> 1",
            &mut ctx,
        );
        assert_exec_matches_eval(
            "f(a, b) { return a >>> b; }",
            &[BoaValue::from(-1.0f64), BoaValue::from(0)],
            "(-1.0) >>> 0",
            &mut ctx,
        );
        assert_exec_matches_eval(
            "f(a, b) { return a / b; }",
            &[BoaValue::from(1), BoaValue::from(0)],
            "1 / 0",
            &mut ctx,
        );

        let min_neg = num_of(run(
            "f(a) { return -a; }",
            &[BoaValue::from(i32::MIN)],
            &mut host,
            &mut ctx,
        ));
        assert_number_bits(min_neg, 2147483648.0, "neg i32::MIN");

        let min_rem = num_of(run(
            "f(a, b) { return a % b; }",
            &[BoaValue::from(i32::MIN), BoaValue::from(-1)],
            &mut host,
            &mut ctx,
        ));
        assert_number_bits(min_rem, -0.0, "i32::MIN % -1");

        for value in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1e20,
            -1e20,
            4294967295.0,
            -2147483648.5,
            1.5,
        ] {
            let literal = js_number_literal(value);
            let arg = BoaValue::from(value);
            assert_exec_matches_eval(
                "f(a) { return a | 0; }",
                std::slice::from_ref(&arg),
                &format!("({literal}) | 0"),
                &mut ctx,
            );
            assert_exec_matches_eval(
                "f(a) { return ~a; }",
                std::slice::from_ref(&arg),
                &format!("~({literal})"),
                &mut ctx,
            );
            assert_exec_matches_eval(
                "f(a) { return a >>> 0; }",
                std::slice::from_ref(&arg),
                &format!("({literal}) >>> 0"),
                &mut ctx,
            );
        }

        let added = str_of(run(
            "f(s, n) { return s + n; }",
            &[str_val("v"), BoaValue::from(i32::MIN)],
            &mut host,
            &mut ctx,
        ));
        let expected = eval(&mut ctx, "'v' + (-2147483648)")
            .as_string()
            .expect("string")
            .to_std_string_lossy();
        assert_eq!(added, expected);
    }

    #[test]
    fn concat_many_matches_boa_string_semantics() {
        let mut ctx = Context::default();
        let mut host = MockHost::new(&[]);

        let long_plan =
            compile("echoLong(prefix, text, suffix) { return `${prefix}|${text}|${suffix}`; }");
        assert!(long_plan
            .ops
            .iter()
            .any(|op| matches!(op, V8PlanOp::ConcatMany { len: 5, .. })));
        assert!(!long_plan
            .ops
            .iter()
            .any(|op| matches!(op, V8PlanOp::Concat { .. })));
        let long_result = str_of(exec_plan(
            &long_plan,
            &[str_val("left"), str_val("middle"), str_val("right")],
            &mut host,
            &mut ctx,
        ));
        let long_expected = eval(&mut ctx, "`left|middle|right`")
            .as_string()
            .expect("string")
            .to_std_string_lossy();
        assert_eq!(long_result, long_expected);

        for text in [BoaValue::from(-42), BoaValue::from(i32::MIN)] {
            let result = str_of(exec_plan(
                &long_plan,
                &[str_val("v"), text.clone(), str_val("end")],
                &mut host,
                &mut ctx,
            ));
            let script = format!(
                "`v|${{({})}}|end`",
                match text.variant() {
                    JsVariant::Integer32(n) => n.to_string(),
                    _ => panic!("expected integer arg"),
                }
            );
            let expected = eval(&mut ctx, &script)
                .as_string()
                .expect("string")
                .to_std_string_lossy();
            assert_eq!(result, expected, "text {script}");
        }

        let wide_plan =
            compile("echoWide(text, n) { return `Ω${text.slice(n % 7)}✓${text.length}`; }");
        assert!(wide_plan
            .ops
            .iter()
            .any(|op| matches!(op, V8PlanOp::ConcatMany { len: 4, .. })));
        assert!(!wide_plan
            .ops
            .iter()
            .any(|op| matches!(op, V8PlanOp::Concat { .. })));
        let units = [0xD800u16, 0x0041, 0x03A9, 0xDF00, 0x4E00, 0x0031];
        let text = BoaValue::from(JsString::from(&units[..]));
        let arg_units = units
            .iter()
            .map(|unit| unit.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        for n in [0i32, 1, 5, 8] {
            let actual = value_of(exec_plan(
                &wide_plan,
                &[text.clone(), BoaValue::from(n)],
                &mut host,
                &mut ctx,
            ))
            .as_string()
            .expect("string")
            .to_vec();
            let script = format!(
                "(function(text, n) {{ return `Ω${{text.slice(n % 7)}}✓${{text.length}}`; }})(String.fromCharCode({arg_units}), {n})"
            );
            let expected = eval(&mut ctx, &script)
                .as_string()
                .expect("string")
                .to_vec();
            assert_eq!(actual, expected, "n {n}");
        }

        let many_plan = compile("f(a) { return `${a}1${a}2${a}3${a}4`; }");
        let chunk_lens: Vec<u8> = many_plan
            .ops
            .iter()
            .filter_map(|op| match op {
                V8PlanOp::ConcatMany { len, .. } => Some(*len),
                _ => None,
            })
            .collect();
        assert_eq!(chunk_lens, vec![6, 3]);
        let many_result = str_of(exec_plan(&many_plan, &[str_val("x")], &mut host, &mut ctx));
        let many_expected = eval(
            &mut ctx,
            "(() => { const a = 'x'; return `${a}1${a}2${a}3${a}4`; })()",
        )
        .as_string()
        .expect("string")
        .to_std_string_lossy();
        assert_eq!(many_result, many_expected);
    }

    #[test]
    fn pingpong_call_param_matches_boa_and_hits_small_scalar_plan() {
        let mut ctx = Context::default();
        eval(
            &mut ctx,
            r#"
            (() => {
                const evt = { id: 4, kind: "tick" };
                const cb = (e, scale) => {
                    const same = e === evt ? 1 : 0;
                    return (Math.imul(e.id, scale) + same) | 0;
                };
                globalThis.__ppEvt = evt;
                globalThis.__ppCb = cb;
                return cb;
            })()
            "#,
        );
        let evt = eval(&mut ctx, "globalThis.__ppEvt");
        let cb = eval(&mut ctx, "globalThis.__ppCb");
        let mut keys = [None, None];
        let purity = cb
            .as_object()
            .expect("cb object")
            .ks_try_call_small_scalar_plan_purity(
                &BoaValue::undefined(),
                &[evt.clone(), BoaValue::from(3)],
                &mut ctx,
                &mut keys,
            );
        assert!(
            purity.is_some(),
            "pingpong cb must be handled by the small scalar plan"
        );

        let plan = compile(
            "emit(evt, cb) { const id = evt.id; const len = evt.kind.length; const out = cb(evt, this.scale); return (out + id + len) | 0; }",
        );
        let mut host = MockHost::new(&[("scale", BoaValue::from(3))]);
        let actual = num_of(exec_plan(
            &plan,
            &[evt.clone(), cb.clone()],
            &mut host,
            &mut ctx,
        ));
        let expected = eval(
            &mut ctx,
            r#"
            (() => {
                const evt = globalThis.__ppEvt;
                const cb = globalThis.__ppCb;
                const id = evt.id;
                const len = evt.kind.length;
                const out = cb(evt, 3);
                return (out + id + len) | 0;
            })()
            "#,
        )
        .as_number()
        .expect("number");
        assert_eq!(actual, expected);
        assert_eq!(actual, 21.0);

        let other = eval(&mut ctx, "({ id: 4, kind: 'tick' })");
        let mut host2 = MockHost::new(&[("scale", BoaValue::from(3))]);
        let actual2 = num_of(exec_plan(&plan, &[other, cb.clone()], &mut host2, &mut ctx));
        let expected2 = eval(
            &mut ctx,
            "(function(evt, cb) { const id = evt.id; const len = evt.kind.length; const out = cb(evt, 3); return (out + id + len) | 0; })({ id: 4, kind: 'tick' }, globalThis.__ppCb)",
        )
        .as_number()
        .expect("number");
        assert_eq!(actual2, expected2);
        assert_eq!(actual2, 20.0);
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

    #[test]
    fn concat_many_preserves_pinned_local_register() {
        let mut ctx = Context::default();
        let src = "f(a) { const x = a; const s = `${x}-${x}`; return `${x}:${s}`; }";
        let mut host = MockHost::new(&[]);
        let got = str_of(run(src, &[str_val("ab")], &mut host, &mut ctx));
        assert_eq!(got, "ab:ab-ab");
    }

    #[test]
    fn pure_num_plan_classification_and_arg_len_fusion() {
        let combine = compile("combine(a, b, label) { return (a + b + label.length) | 0; }");
        assert!(combine
            .ops
            .iter()
            .any(|op| matches!(op, V8PlanOp::LoadArgLen { arg: 2, .. })));
        assert!(!combine
            .ops
            .iter()
            .any(|op| matches!(op, V8PlanOp::LoadLength { .. })));
        assert!(combine.is_pure_num);
        for src in [
            "step() { this.acc = (this.acc + 1) & 0xffff; return this.acc; }",
            "inc(n) { return (this.acc + n) | 0; }",
            "mix(a, b) { return (Math.imul(a, 7) + b) | 0; }",
            "total() { return (this.a * 3 + this.b * 7) | 0; }",
            "sum5(a, b, c, d, e) { return (a + b * 2 + c * 3 + d * 4 + e * 5) | 0; }",
            "get next() { this.calls = (this.calls + 1) & 0xffff; return (this.base + this.calls) | 0; }",
            "set next(v) { this.base = v & 0xffff; }",
            "set label(v) { this.base = (this.base + v.length) & 0xffff; }",
        ] {
            let plan = compile(src);
            assert!(plan.is_pure_num, "expected pure num plan for: {src}");
        }
        for src in [
            "echoLong(prefix, text, suffix) { return `${prefix}|${text}|${suffix}`; }",
            "echoWide(text, n) { return `Ω${text.slice(n % 7)}✓${text.length}`; }",
            "emit(evt, cb) { const id = evt.id; const len = evt.kind.length; const out = cb(evt, this.scale); return (out + id + len) | 0; }",
            "get label() { return \"v\" + (this.base & 7); }",
        ] {
            let plan = compile(src);
            assert!(!plan.is_pure_num, "expected non-pure plan for: {src}");
        }
    }

    #[test]
    fn pure_num_executor_matches_boa_bits() {
        let mut ctx = Context::default();
        let cases: &[(&str, &[BoaValue], &str)] = &[
            ("f(a) { return a; }", &[BoaValue::from(-0.0f64)], "-0"),
            (
                "f(a) { return a + 1; }",
                &[BoaValue::from(f64::NAN)],
                "NaN + 1",
            ),
            (
                "f(a) { return a + 1; }",
                &[BoaValue::from(f64::INFINITY)],
                "Infinity + 1",
            ),
            (
                "f(a) { return a + 1; }",
                &[BoaValue::from(f64::NEG_INFINITY)],
                "-Infinity + 1",
            ),
            (
                "f(a, b) { return a * b; }",
                &[BoaValue::from(0), BoaValue::from(-1)],
                "0 * -1",
            ),
            (
                "f(a, b) { return a % b; }",
                &[BoaValue::from(-5), BoaValue::from(5)],
                "-5 % 5",
            ),
            (
                "f(a, b) { return a >>> b; }",
                &[BoaValue::from(-1), BoaValue::from(0)],
                "-1 >>> 0",
            ),
            (
                "f(a, b) { return a / b; }",
                &[BoaValue::from(i32::MIN), BoaValue::from(-1)],
                "(-2147483648) / -1",
            ),
            (
                "f(a, b) { return a % b; }",
                &[BoaValue::from(-4), BoaValue::from(2)],
                "-4 % 2",
            ),
            (
                "f(a, b) { return Math.imul(a, b); }",
                &[BoaValue::from(0x7fff_ffff_i32), BoaValue::from(3)],
                "Math.imul(2147483647, 3)",
            ),
            ("f(a) { return ~a; }", &[BoaValue::from(-0.0f64)], "~(-0)"),
            (
                "f(a, b) { return a << b; }",
                &[BoaValue::from(1), BoaValue::from(31)],
                "1 << 31",
            ),
            (
                "f(a, b) { return a >> b; }",
                &[BoaValue::from(-1), BoaValue::from(1)],
                "-1 >> 1",
            ),
            (
                "f(a) { return -a; }",
                &[BoaValue::from(i32::MIN)],
                "-(-2147483648)",
            ),
        ];
        for &(src, args, script) in cases {
            let plan = compile(src);
            assert!(plan.is_pure_num);
            let mut this_vals = [0.0f64; MAX_THIS_PROPS];
            let (val, mask) = exec_v8_pure_num_plan(&plan, args, &mut this_vals, 0, true)
                .unwrap_or_else(|| panic!("pure exec returned None for: {src}"));
            assert_eq!(mask, 0);
            let actual = val
                .as_number()
                .unwrap_or_else(|| panic!("expected number for: {src}"));
            let expected = eval(&mut ctx, script).as_number().expect("number");
            assert_number_bits(actual, expected, src);
        }
        let rem = compile("f(a, b) { return a % b; }");
        let mut this_vals = [0.0f64; MAX_THIS_PROPS];
        let (val, _) = exec_v8_pure_num_plan(
            &rem,
            &[BoaValue::from(i32::MIN), BoaValue::from(-1)],
            &mut this_vals,
            0,
            true,
        )
        .expect("int rem");
        assert_number_bits(val.as_number().expect("number"), -0.0, "i32::MIN % -1");
    }

    #[test]
    fn pure_num_executor_this_commit_and_bails() {
        let mut ctx = Context::default();
        let step = compile("step() { this.acc = (this.acc + 1) & 0xffff; return this.acc; }");
        let mut this_vals = [1.0f64, 0.0, 0.0, 0.0];
        let (val, mask) =
            exec_v8_pure_num_plan(&step, &[], &mut this_vals, 1, true).expect("pure step");
        assert_eq!(mask, 1);
        assert_number_bits(
            val.as_number().expect("number"),
            eval(&mut ctx, "(1 + 1) & 0xffff")
                .as_number()
                .expect("number"),
            "step",
        );
        assert_eq!(this_vals[0], 2.0);

        let mut this_vals = [1.0f64, 0.0, 0.0, 0.0];
        assert!(
            exec_v8_pure_num_plan(&step, &[], &mut this_vals, 0, true).is_none(),
            "read-only this prop must bail"
        );
        assert_eq!(this_vals[0], 1.0, "no partial mutation on writable bail");

        let getter = compile(
            "get next() { this.calls = (this.calls + 1) & 0xffff; return (this.base + this.calls) | 0; }",
        );
        let calls_i = getter
            .this_props
            .iter()
            .position(|p| p.as_ref() == "calls")
            .expect("calls prop");
        let base_i = getter
            .this_props
            .iter()
            .position(|p| p.as_ref() == "base")
            .expect("base prop");
        let mut this_vals = [0.0f64; MAX_THIS_PROPS];
        this_vals[base_i] = 100.0;
        let writable = (1u8 << calls_i) | (1u8 << base_i);
        let (val, mask) =
            exec_v8_pure_num_plan(&getter, &[], &mut this_vals, writable, true).expect("getter");
        assert_eq!(mask, 1u8 << calls_i);
        assert_eq!(val.as_number(), Some(101.0));
        assert_eq!(this_vals[calls_i], 1.0);
        assert_eq!(this_vals[base_i], 100.0);

        let pair = compile("pair() { this.a = 1; this.b = 2; return this.a; }");
        let a_i = pair
            .this_props
            .iter()
            .position(|p| p.as_ref() == "a")
            .expect("a prop");
        let b_i = pair
            .this_props
            .iter()
            .position(|p| p.as_ref() == "b")
            .expect("b prop");
        let mut this_vals = [0.0f64; MAX_THIS_PROPS];
        let writable = (1u8 << a_i) | (1u8 << b_i);
        let (val, mask) =
            exec_v8_pure_num_plan(&pair, &[], &mut this_vals, writable, true).expect("pair");
        assert_eq!(mask, writable);
        assert_eq!(val.as_number(), Some(1.0));
        assert_eq!(this_vals[a_i], 1.0);
        assert_eq!(this_vals[b_i], 2.0);

        let mut this_vals = [0.0f64; MAX_THIS_PROPS];
        assert!(
            exec_v8_pure_num_plan(&pair, &[], &mut this_vals, 1u8 << a_i, true).is_none(),
            "second write to read-only prop must bail"
        );
        assert_eq!(this_vals[a_i], 0.0, "no partial mutation on later bail");
        assert_eq!(this_vals[b_i], 0.0);

        let mix = compile("mix(a, b) { return (Math.imul(a, 7) + b) | 0; }");
        let mut this_vals = [0.0f64; MAX_THIS_PROPS];
        let args = [BoaValue::from(7_i32), BoaValue::from(6_i32)];
        assert!(
            exec_v8_pure_num_plan(&mix, &args, &mut this_vals, 0, false).is_none(),
            "impure Math.imul must bail"
        );
        let (val, mask) =
            exec_v8_pure_num_plan(&mix, &args, &mut this_vals, 0, true).expect("pristine imul");
        assert_eq!(mask, 0);
        assert_number_bits(
            val.as_number().expect("number"),
            eval(
                &mut ctx,
                "(function(a, b) { return (Math.imul(a, 7) + b) | 0; })(7, 6)",
            )
            .as_number()
            .expect("number"),
            "mix",
        );

        let inc = compile("inc(n) { return (this.acc + n) | 0; }");
        let mut this_vals = [10.0f64, 0.0, 0.0, 0.0];
        assert!(
            exec_v8_pure_num_plan(&inc, &[BoaValue::from(true)], &mut this_vals, 1, true).is_none(),
            "non-numeric arg must fall back"
        );
        assert_eq!(this_vals[0], 10.0);

        let partial = compile("f(a) { this.x = 1; return a | 0; }");
        let mut this_vals = [7.0f64, 0.0, 0.0, 0.0];
        assert!(
            exec_v8_pure_num_plan(&partial, &[BoaValue::from(true)], &mut this_vals, 1, true)
                .is_none(),
            "non-numeric arg after staged write must fall back"
        );
        assert_eq!(this_vals[0], 7.0, "staged write must not mutate this_vals");

        let length = compile("f(s) { return s.length; }");
        let mut this_vals = [0.0f64; MAX_THIS_PROPS];
        assert!(
            exec_v8_pure_num_plan(&length, &[BoaValue::from(7)], &mut this_vals, 0, true).is_none(),
            "non-string LoadArgLen must fall back"
        );
        assert!(
            exec_v8_pure_num_plan(&length, &[], &mut this_vals, 0, true).is_none(),
            "missing arg LoadArgLen must fall back"
        );
        let (val, mask) =
            exec_v8_pure_num_plan(&length, &[str_val("abc")], &mut this_vals, 0, true)
                .expect("string length");
        assert_eq!(mask, 0);
        assert_eq!(val.as_number(), Some(3.0));

        let long =
            compile("echoLong(prefix, text, suffix) { return `${prefix}|${text}|${suffix}`; }");
        assert!(
            exec_v8_pure_num_plan(
                &long,
                &[str_val("a"), str_val("b"), str_val("c")],
                &mut this_vals,
                0,
                true,
            )
            .is_none(),
            "non-pure plan must be rejected by the pure executor"
        );
    }

    #[test]
    fn pure_ctor_plan_compiles_and_executes_class_and_function() {
        let mut ctx = Context::default();

        let class_src = "class V8Class { constructor(a, b) { this.a = a; this.b = b; } total() { return (this.a * 3 + this.b * 7) | 0; } }";
        let plan = compile_pure_v8_ctor_plan(class_src).expect("class plan");
        assert_eq!(plan.param_count, 2);
        assert!(!plan.uses_math_imul);
        assert_eq!(plan.fields.len(), 2);
        assert_eq!(plan.fields[0].key.as_ref(), "a");
        assert_eq!(plan.fields[1].key.as_ref(), "b");
        let out =
            exec_pure_v8_ctor_plan(&plan, &[BoaValue::from(2_i32), BoaValue::from(3_i32)], true)
                .expect("class exec");
        assert_eq!(out[0], 2.0);
        assert_eq!(out[1], 3.0);
        let expected_a = eval(
            &mut ctx,
            &format!("(() => {{ {class_src}; return new V8Class(2, 3).a; }})()"),
        )
        .as_number();
        assert_eq!(expected_a, Some(out[0]));
        let expected_b = eval(
            &mut ctx,
            &format!("(() => {{ {class_src}; return new V8Class(2, 3).b; }})()"),
        )
        .as_number();
        assert_eq!(expected_b, Some(out[1]));
        let expected_total = eval(
            &mut ctx,
            &format!("(() => {{ {class_src}; return new V8Class(2, 3).total(); }})()"),
        )
        .as_number();
        assert_eq!(expected_total, Some(27.0));

        let fn_src = "function Point(x, y) { this.x = (x + 1) | 0; this.y = Math.imul(y, 3); }";
        let plan = compile_pure_v8_ctor_plan(fn_src).expect("function plan");
        assert_eq!(plan.param_count, 2);
        assert!(plan.uses_math_imul);
        assert_eq!(plan.fields.len(), 2);
        assert_eq!(plan.fields[0].key.as_ref(), "x");
        assert_eq!(plan.fields[1].key.as_ref(), "y");
        let args = [BoaValue::from(4_i32), BoaValue::from(5_i32)];
        let out = exec_pure_v8_ctor_plan(&plan, &args, true).expect("function exec");
        assert_eq!(out[0], 5.0);
        assert_eq!(out[1], 15.0);
        assert!(exec_pure_v8_ctor_plan(&plan, &args, false).is_none());
        let expected_x = eval(
            &mut ctx,
            &format!("(() => {{ {fn_src}; return new Point(4, 5).x; }})()"),
        )
        .as_number();
        assert_eq!(expected_x, Some(out[0]));
        let expected_y = eval(
            &mut ctx,
            &format!("(() => {{ {fn_src}; return new Point(4, 5).y; }})()"),
        )
        .as_number();
        assert_eq!(expected_y, Some(out[1]));

        let float_args = [BoaValue::from(2.5f64), BoaValue::from(4.0f64)];
        let float_out =
            exec_pure_v8_ctor_plan(&plan, &float_args, true).expect("float function exec");
        assert_eq!(float_out[0], 3.0);
        assert_eq!(float_out[1], 12.0);

        let box_src = r#"class Box {
  /* lead */ ;
  get value() { // }
    return this.v;
  }
  set value(next) { this.v = next; }
  scale(n) { const s = "}"; return this.v * n; }
  constructor(a) { "use strict"; this.v = a * 2 + 1; }
  ;
}"#;
        let plan = compile_pure_v8_ctor_plan(box_src).expect("box plan");
        assert_eq!(plan.param_count, 1);
        assert!(!plan.uses_math_imul);
        assert_eq!(plan.fields.len(), 1);
        assert_eq!(plan.fields[0].key.as_ref(), "v");
        let out = exec_pure_v8_ctor_plan(&plan, &[BoaValue::from(4_i32)], true).expect("box exec");
        assert_eq!(out[0], 9.0);
        let expected = eval(
            &mut ctx,
            &format!("(() => {{ {box_src}; return new Box(4).value; }})()"),
        )
        .as_number();
        assert_eq!(expected, Some(out[0]));

        let no_semi = compile_pure_v8_ctor_plan("class E { constructor(a) { this.a = a } }")
            .expect("no semi");
        assert_eq!(no_semi.param_count, 1);
        let out =
            exec_pure_v8_ctor_plan(&no_semi, &[BoaValue::from(6_i32)], true).expect("no semi exec");
        assert_eq!(out[0], 6.0);

        let anon = compile_pure_v8_ctor_plan("function(x, y) { this.x = x; this.y = y; }")
            .expect("anon plan");
        assert_eq!(anon.param_count, 2);
        let out =
            exec_pure_v8_ctor_plan(&anon, &[BoaValue::from(1_i32), BoaValue::from(2_i32)], true)
                .expect("anon exec");
        assert_eq!(out[0], 1.0);
        assert_eq!(out[1], 2.0);
    }

    #[test]
    fn pure_ctor_plan_rejects_disallowed_shapes() {
        let rejected = [
            "class B extends A { constructor(a) { super(); this.a = a; } }",
            "class C { x = 1; constructor(a) { this.a = a; } }",
            "class C { static { sideEffect(); } constructor(a) { this.a = a; } }",
            "class C { static m() { return 1; } constructor(a) { this.a = a; } }",
            "class C { #x = 1; constructor(a) { this.a = a; } }",
            "class C { constructor(a) { this.#x = a; } }",
            "class C { [m]() {} constructor(a) { this.a = a; } }",
            "class C { *m() {} constructor(a) { this.a = a; } }",
            "class C { async m() {} constructor(a) { this.a = a; } }",
            "class { constructor(a) { this.a = a; } }",
            "class C { m() { return 1; } }",
            "class C { constructor(a) { } }",
            "class C { constructor(a) { this.a = a; } constructor(b) { this.b = b; } }",
            "class C { get constructor() { return 1; } constructor(a) { this.a = a; } }",
            "class C { constructor(a) { return this; } }",
            "class C { constructor(a) { return {}; } }",
            "class C { constructor(a) { if (a) { this.a = a; } } }",
            "class C { constructor(a) { for (;;) {} } }",
            "class C { constructor(a) { while (a) {} } }",
            "class C { constructor(a) { switch (a) {} } }",
            "class C { constructor(a) { try {} catch (e) {} } }",
            "class C { constructor(a) { throw 1; } }",
            "class C { constructor(a) { delete this.a; } }",
            "class C { constructor(a) { const x = a; this.a = x; } }",
            "class C { constructor(a) { this.a = a; this.b = this.a; } }",
            "class C { constructor(a) { this.a = a + outer; } }",
            "class C { constructor(a) { this.a = a instanceof Object ? 1 : 0; } }",
            "class C { constructor(a) { this.a = \"x\"; } }",
            "class C { constructor(a) { this.a = `x`; } }",
            "class C { constructor(a) { this.a = [a]; } }",
            "class C { constructor(a) { this.a = { x: a }; } }",
            "class C { constructor(a) { this.a = typeof a; } }",
            "class C { constructor(a) { this.a = void 0; } }",
            "class C { constructor(a) { this.a = a in this; } }",
            "class C { constructor(a) { this.a = new Object(); } }",
            "class C { constructor(a) { this.a = (() => a)(); } }",
            "class C { constructor(a) { this.a = a(); } }",
            "class C { constructor(a) { this.a = a; this.a = a + 1; } }",
            "class C { constructor(a) { this.__proto__ = a; } }",
            "class C { constructor(a) { this.constructor = a; } }",
            "class C { constructor(a) { this.prototype = a; } }",
            "class C { constructor(a = 1) { this.a = a; } }",
            "class C { constructor(...a) { this.a = 1; } }",
            "class C { constructor({a}) { this.a = 1; } }",
            "class C { constructor([a]) { this.a = 1; } }",
            "class C { constructor(a, b, c, d) { this.a = a; } }",
            "class C { constructor(a, a) { this.a = a; } }",
            "class C { constructor(Math) { this.a = Math; } }",
            "class C { constructor(this) { this.a = 1; } }",
            "class C { constructor(eval) { this.a = 1; } }",
            "class C { constructor(arguments) { this.a = 1; } }",
            "async function C(a) { this.a = a; }",
            "function* C(a) { this.a = a; }",
            "function C(a) { return a; }",
            "function C(a) { this.a = a; } extra",
            "class C { constructor(a) { this.a = a; } } extra",
            "class C { constructor(a) { this.a = a; } this.e = a; }",
            "class C { constructor(a) { this.a = a; this.b = a; this.c = a; this.d = a; this.e = a; } }",
        ];
        for source in rejected {
            assert!(
                compile_pure_v8_ctor_plan(source).is_none(),
                "expected pure ctor rejection for: {source}"
            );
        }
    }

    #[test]
    fn pure_ctor_exec_rejects_non_numeric_args() {
        let plan =
            compile_pure_v8_ctor_plan("class C { constructor(a, b) { this.a = a; this.b = b; } }")
                .expect("plan");
        assert!(
            exec_pure_v8_ctor_plan(&plan, &[BoaValue::from(true), BoaValue::from(1)], true)
                .is_none()
        );
        assert!(
            exec_pure_v8_ctor_plan(&plan, &[BoaValue::undefined(), BoaValue::from(1)], true)
                .is_none()
        );
        assert!(exec_pure_v8_ctor_plan(&plan, &[str_val("1"), BoaValue::from(1)], true).is_none());
        assert!(exec_pure_v8_ctor_plan(
            &plan,
            &[BoaValue::from(1), BoaValue::from(2), BoaValue::from(true)],
            true,
        )
        .is_none());
        assert!(exec_pure_v8_ctor_plan(&plan, &[BoaValue::from(1)], true).is_none());
        let out = exec_pure_v8_ctor_plan(
            &plan,
            &[
                BoaValue::from(7_i32),
                BoaValue::from(9_i32),
                BoaValue::from(11_i32),
            ],
            true,
        )
        .expect("numeric args with extra numeric arg");
        assert_eq!(out[0], 7.0);
        assert_eq!(out[1], 9.0);

        let unused_missing =
            compile_pure_v8_ctor_plan("class D { constructor(a, b) { this.a = a + 1; } }")
                .expect("unused param plan");
        let out = exec_pure_v8_ctor_plan(&unused_missing, &[BoaValue::from(4_i32)], true)
            .expect("unused missing param");
        assert_eq!(out[0], 5.0);
    }

    #[test]
    fn mock_element_branded_plans_compile_and_execute() {
        let mut ctx = Context::default();
        let attrs = eval(
            &mut ctx,
            "({ tag: 'div', id: 'main', class: 'hero', style: 'color:red', children: [] })",
        );
        let attrs_obj = attrs.as_object().expect("attrs object");
        let children = eval(&mut ctx, "[]");

        let tag_plan = compile("get tagName() { this._brand(); return this._tag; }");
        assert_eq!(tag_plan.brand_method.as_deref(), Some("_brand"));
        assert!(tag_plan.uses_this);
        assert!(!tag_plan.is_pure_num);
        let mut host = MockHost::new(&[("_tag", str_val("div"))]);
        assert_eq!(
            str_of(exec_plan(&tag_plan, &[], &mut host, &mut ctx)),
            "div"
        );

        let id_plan = compile("get id() { this._brand(); return this._attrs.id || \"\"; }");
        assert!(id_plan
            .ops
            .iter()
            .any(|op| matches!(op, V8PlanOp::LogicalOrStr { .. })));
        let mut host = MockHost::new(&[("_attrs", attrs.clone())])
            .add_host_proxy(attrs_obj.clone())
            .add_proxy_prop(&attrs_obj, "id", str_val("main"));
        assert_eq!(
            str_of(exec_plan(&id_plan, &[], &mut host, &mut ctx)),
            "main"
        );
        let empty_attrs = eval(&mut ctx, "({})");
        let empty_obj = empty_attrs.as_object().expect("empty object");
        let mut host = MockHost::new(&[("_attrs", empty_attrs)])
            .add_host_proxy(empty_obj.clone())
            .add_proxy_prop(&empty_obj, "id", BoaValue::from(0));
        assert_eq!(str_of(exec_plan(&id_plan, &[], &mut host, &mut ctx)), "");

        let class_plan =
            compile("get className() { this._brand(); return this._attrs.class || \"\"; }");
        let mut host = MockHost::new(&[("_attrs", attrs.clone())])
            .add_host_proxy(attrs_obj.clone())
            .add_proxy_prop(&attrs_obj, "class", str_val("hero"));
        let class_value = str_of(exec_plan(&class_plan, &[], &mut host, &mut ctx));
        assert_eq!(class_value, "hero");

        let attrs_plan = compile("get attributes() { this._brand(); return this._attrs; }");
        let mut host = MockHost::new(&[("_attrs", attrs.clone())]);
        let result = value_of(exec_plan(&attrs_plan, &[], &mut host, &mut ctx));
        let result_obj = result.as_object().expect("attributes object");
        assert!(JsObject::equals(&result_obj, &attrs_obj));

        let style_plan =
            compile("get style() { this._brand(); return this._attrs.style || \"\"; }");
        let mut host = MockHost::new(&[("_attrs", attrs.clone())])
            .add_host_proxy(attrs_obj.clone())
            .add_proxy_prop(&attrs_obj, "style", str_val("color:red"));
        assert_eq!(
            str_of(exec_plan(&style_plan, &[], &mut host, &mut ctx)),
            "color:red"
        );

        let children_plan =
            compile("get children() { this._brand(); return this._attrs.children; }");
        let mut host = MockHost::new(&[("_attrs", attrs.clone())])
            .add_host_proxy(attrs_obj.clone())
            .add_proxy_prop(&attrs_obj, "children", children.clone());
        let result = value_of(exec_plan(&children_plan, &[], &mut host, &mut ctx));
        let result_obj = result.as_object().expect("children object");
        let children_obj = children.as_object().expect("children array");
        assert!(JsObject::equals(&result_obj, &children_obj));

        let get_attr = compile(
            "getAttribute(name) { this._brand(); const value = this._attrs[name]; return value === undefined ? null : value; }",
        );
        assert_eq!(get_attr.param_count, 1);
        assert!(get_attr.uses_this);
        assert!(get_attr
            .ops
            .iter()
            .any(|op| matches!(op, V8PlanOp::LoadDynProp { .. })));
        assert!(get_attr
            .ops
            .iter()
            .any(|op| matches!(op, V8PlanOp::SelectUndef { .. })));
        let mut host = MockHost::new(&[("_attrs", attrs.clone())])
            .add_host_proxy(attrs_obj.clone())
            .add_proxy_prop(&attrs_obj, "id", str_val("main"))
            .add_proxy_prop(&attrs_obj, "data-x", str_val("yes"));
        assert_eq!(
            str_of(exec_plan(&get_attr, &[str_val("id")], &mut host, &mut ctx)),
            "main"
        );
        let missing = value_of(exec_plan(
            &get_attr,
            &[str_val("missing")],
            &mut host,
            &mut ctx,
        ));
        assert!(missing.is_null());

        let set_attr = compile(
            "setAttribute(name, value) { this._brand(); this._attrs[name] = String(value); }",
        );
        assert_eq!(set_attr.param_count, 2);
        assert!(set_attr.uses_string_ctor);
        assert!(set_attr
            .ops
            .iter()
            .any(|op| matches!(op, V8PlanOp::ToStringPrim { .. })));
        assert!(set_attr
            .ops
            .iter()
            .any(|op| matches!(op, V8PlanOp::SetDynProp { .. })));
        assert!(!set_attr.is_pure_num);
        let mut host = MockHost::new(&[("_attrs", attrs.clone())])
            .add_host_proxy(attrs_obj.clone())
            .add_proxy_prop(&attrs_obj, "id", str_val("main"));
        let out = value_of(exec_plan(
            &set_attr,
            &[str_val("data-n"), BoaValue::from(42)],
            &mut host,
            &mut ctx,
        ));
        assert!(out.is_undefined());
        assert_eq!(host.proxy_writes.len(), 1);
        assert_eq!(host.proxy_writes[0].0, "data-n");
        assert_eq!(
            host.proxy_writes[0]
                .1
                .as_string()
                .expect("string")
                .to_std_string_lossy(),
            "42"
        );
    }

    #[test]
    fn brand_method_must_be_first_statement() {
        let mut ctx = Context::default();
        let plan = compile("get id() { this._brand(); return this._attrs.id; }");
        assert_eq!(plan.brand_method.as_deref(), Some("_brand"));
        assert!(plan.uses_this);

        for source in [
            "get x() { const t = this._tag; this._brand(); return t; }",
            "get x() { this._tag = 1; this._brand(); return this._tag; }",
            "f() { this._brand(); this._brand(); return 1; }",
            "f() { this._brand(1); return 1; }",
            "() => { this._brand(); return 1; }",
        ] {
            assert_no_plan(source);
        }
        let brand_only = compile("f() { this._brand(); }");
        assert_eq!(brand_only.brand_method.as_deref(), Some("_brand"));
        assert!(value_of(run(
            "f() { this._brand(); }",
            &[],
            &mut MockHost::new(&[]),
            &mut ctx
        ))
        .is_undefined());

        let mut host = MockHost::new(&[("_tag", str_val("div"))]).with_brand_pristine(false);
        let plan = compile("get tagName() { this._brand(); return this._tag; }");
        assert_eq!(plan.brand_method.as_deref(), Some("_brand"));
        let blocked = exec_plan(&plan, &[], &mut host, &mut ctx);
        assert!(matches!(blocked, V8PlanExec::Bail));
        let mut host = MockHost::new(&[("_tag", str_val("div"))]);
        assert_eq!(str_of(exec_plan(&plan, &[], &mut host, &mut ctx)), "div");
    }

    #[test]
    fn new_plan_negative_controls() {
        let mut ctx = Context::default();

        assert_no_plan("f() { const String = 1; return String(2); }");
        let shadowed_param = compile("f(String, x) { return String(x); }");
        assert!(!shadowed_param.uses_string_ctor);
        assert!(shadowed_param.has_call_param);
        assert!(!shadowed_param
            .ops
            .iter()
            .any(|op| matches!(op, V8PlanOp::ToStringPrim { .. })));
        let mut host = MockHost::new(&[]);
        let cb = eval(&mut ctx, "(function(x) { return x + 1; })");
        assert_eq!(
            num_of(exec_plan(
                &shadowed_param,
                &[cb, BoaValue::from(4)],
                &mut host,
                &mut ctx
            )),
            5.0
        );

        assert_no_plan("f(undefined) { return this._attrs.x === undefined ? null : 1; }");
        assert_no_plan(
            "f() { const undefined = 1; return this._attrs.x === undefined ? null : 1; }",
        );

        let to_str = compile("f(x) { return String(x); }");
        assert!(to_str.uses_string_ctor);
        assert!(!to_str.is_pure_num);
        let mut host = MockHost::new(&[]);
        let obj = eval(
            &mut ctx,
            "globalThis.__ks_str_hits = 0; ({ valueOf() { globalThis.__ks_str_hits++; return 'bad'; } })",
        );
        assert!(matches!(
            exec_plan(&to_str, &[obj], &mut host, &mut ctx),
            V8PlanExec::Bail
        ));
        assert_eq!(
            eval(&mut ctx, "globalThis.__ks_str_hits").as_number(),
            Some(0.0)
        );
        let sym = eval(&mut ctx, "Symbol('s')");
        assert!(matches!(
            exec_plan(&to_str, &[sym], &mut host, &mut ctx),
            V8PlanExec::Bail
        ));
        let big = eval(&mut ctx, "1n");
        assert!(matches!(
            exec_plan(&to_str, &[big], &mut host, &mut ctx),
            V8PlanExec::Bail
        ));
        let mut impure = MockHost::new(&[]).with_string_ctor_pristine(false);
        assert!(matches!(
            exec_plan(&to_str, &[str_val("ok")], &mut impure, &mut ctx),
            V8PlanExec::Bail
        ));

        for (arg, expected) in [
            (BoaValue::from(-42_i32), "-42"),
            (BoaValue::from(i32::MIN), "-2147483648"),
            (BoaValue::from(1.5_f64), "1.5"),
            (BoaValue::from(-0.0_f64), "0"),
            (BoaValue::from(f64::NAN), "NaN"),
            (BoaValue::from(f64::INFINITY), "Infinity"),
            (BoaValue::from(f64::NEG_INFINITY), "-Infinity"),
            (BoaValue::from(true), "true"),
            (BoaValue::from(false), "false"),
            (BoaValue::null(), "null"),
            (BoaValue::undefined(), "undefined"),
            (str_val("abc"), "abc"),
        ] {
            let mut host = MockHost::new(&[]);
            assert_eq!(
                str_of(exec_plan(&to_str, &[arg], &mut host, &mut ctx)),
                expected
            );
        }

        let set_attr = compile(
            "setAttribute(name, value) { this._brand(); this._attrs[name] = String(value); }",
        );
        let attrs = eval(&mut ctx, "({})");
        let attrs_obj = attrs.as_object().expect("attrs object");
        let mut host = MockHost::new(&[("_attrs", attrs.clone())])
            .add_host_proxy(attrs_obj)
            .with_proxy_write_ok(false);
        let outcome = exec_plan(
            &set_attr,
            &[str_val("data-x"), str_val("v")],
            &mut host,
            &mut ctx,
        );
        assert!(matches!(outcome, V8PlanExec::Bail));
        assert!(host.proxy_writes.is_empty());

        let mut host = MockHost::new(&[("_attrs", attrs)]);
        let outcome = exec_plan(
            &set_attr,
            &[str_val("data-x"), BoaValue::from(7)],
            &mut host,
            &mut ctx,
        );
        assert!(matches!(outcome, V8PlanExec::Bail));
        assert!(host.proxy_writes.is_empty());

        for source in [
            "f(o) { this.a = 1; this.b[o] = 2; }",
            "f(o) { this.b[o] = 2; this.a = 1; }",
            "f(o) { this.b[o] = 1; this.b[o] = 2; }",
            "f(o, cb) { const r = cb(); this.b[o] = r; }",
            "f(o) { this.b[o] = 1; return this.b[o]; }",
        ] {
            assert_no_plan(source);
        }
    }

    #[test]
    fn logical_or_str_and_select_undef_match_boa() {
        let mut ctx = Context::default();
        let mut host = MockHost::new(&[]);
        assert_eq!(
            num_of(run(
                "f(a) { return a || \"fallback\"; }",
                &[BoaValue::from(5)],
                &mut host,
                &mut ctx
            )),
            5.0
        );
        assert_eq!(
            str_of(run(
                "f(a) { return a || \"fallback\"; }",
                &[BoaValue::from(0)],
                &mut host,
                &mut ctx
            )),
            "fallback"
        );
        assert_eq!(
            str_of(run(
                "f(a) { return a || \"fallback\"; }",
                &[str_val("")],
                &mut host,
                &mut ctx
            )),
            "fallback"
        );
        assert_eq!(
            str_of(run(
                "f(a) { return a || \"fallback\"; }",
                &[str_val("keep")],
                &mut host,
                &mut ctx
            )),
            "keep"
        );
        let kept_bool = value_of(run(
            "f(a) { return a || \"fallback\"; }",
            &[BoaValue::from(true)],
            &mut host,
            &mut ctx,
        ));
        assert_eq!(kept_bool.as_boolean(), Some(true));

        let plan = compile("f(a) { return a === undefined ? null : a; }");
        assert!(plan
            .ops
            .iter()
            .any(|op| matches!(op, V8PlanOp::SelectUndef { .. })));
        let undef = value_of(exec_plan(
            &plan,
            &[BoaValue::undefined()],
            &mut host,
            &mut ctx,
        ));
        assert!(undef.is_null());
        let kept = value_of(exec_plan(&plan, &[BoaValue::from(3)], &mut host, &mut ctx));
        assert_eq!(kept.as_number(), Some(3.0));
    }
}
