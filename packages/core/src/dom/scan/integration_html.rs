// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Tracks open HTML elements inside foreign-content integration points.

#[derive(Clone, Copy, PartialEq, Eq)]
enum HtmlOpenKind {
    P,
    Li,
    Dd,
    Dt,
    Heading,
    Button,
    A,
    Nobr,
    Option,
    Optgroup,
    Select,
    Table,
    Form,
    List,
    PreListing,
    Ruby,
    Rb,
    Rtc,
    Rt,
    Rp,
    ScopeBarrier,
    Other,
}

impl HtmlOpenKind {
    fn is_implied_end(self) -> bool {
        matches!(
            self,
            Self::Dd
                | Self::Dt
                | Self::Li
                | Self::Optgroup
                | Self::Option
                | Self::P
                | Self::Rb
                | Self::Rp
                | Self::Rt
                | Self::Rtc
        )
    }

    fn is_default_scope_barrier(self) -> bool {
        matches!(self, Self::Table | Self::ScopeBarrier)
    }

    fn is_button_scope_barrier(self) -> bool {
        matches!(self, Self::Table | Self::ScopeBarrier | Self::Button)
    }

    fn is_list_item_scope_barrier(self) -> bool {
        matches!(self, Self::Table | Self::ScopeBarrier | Self::List)
    }

    fn is_extra_special_barrier(self) -> bool {
        matches!(
            self,
            Self::List
                | Self::Table
                | Self::Form
                | Self::Heading
                | Self::Button
                | Self::Select
                | Self::PreListing
                | Self::ScopeBarrier
                | Self::Dd
                | Self::Dt
                | Self::Li
        )
    }
}

#[derive(Clone, Copy)]
struct HtmlOpen {
    kind: HtmlOpenKind,
    name_hash: u64,
}

impl HtmlOpen {
    fn new(name: &[u8]) -> Self {
        Self {
            kind: html_open_kind(name),
            name_hash: html_name_hash(name),
        }
    }
}

fn html_name_hash(name: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in name {
        hash ^= u64::from(byte.to_ascii_lowercase());
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn html_open_kind(name: &[u8]) -> HtmlOpenKind {
    match name {
        b"p" => HtmlOpenKind::P,
        b"li" => HtmlOpenKind::Li,
        b"dd" => HtmlOpenKind::Dd,
        b"dt" => HtmlOpenKind::Dt,
        b"h1" | b"h2" | b"h3" | b"h4" | b"h5" | b"h6" => HtmlOpenKind::Heading,
        b"button" => HtmlOpenKind::Button,
        b"a" => HtmlOpenKind::A,
        b"nobr" => HtmlOpenKind::Nobr,
        b"option" => HtmlOpenKind::Option,
        b"optgroup" => HtmlOpenKind::Optgroup,
        b"select" => HtmlOpenKind::Select,
        b"table" => HtmlOpenKind::Table,
        b"form" => HtmlOpenKind::Form,
        b"ul" | b"ol" => HtmlOpenKind::List,
        b"pre" | b"listing" | b"xmp" => HtmlOpenKind::PreListing,
        b"ruby" => HtmlOpenKind::Ruby,
        b"rb" => HtmlOpenKind::Rb,
        b"rtc" => HtmlOpenKind::Rtc,
        b"rt" => HtmlOpenKind::Rt,
        b"rp" => HtmlOpenKind::Rp,
        b"article" | b"aside" | b"blockquote" | b"center" | b"details" | b"dialog" | b"dir"
        | b"dl" | b"fieldset" | b"figcaption" | b"figure" | b"footer" | b"header" | b"hgroup"
        | b"main" | b"menu" | b"nav" | b"search" | b"section" | b"summary" | b"marquee"
        | b"object" | b"applet" | b"iframe" | b"textarea" | b"noscript" | b"noembed"
        | b"noframes" => HtmlOpenKind::ScopeBarrier,
        _ => HtmlOpenKind::Other,
    }
}

fn counts_html_depth(name: &[u8]) -> bool {
    !is_non_stacking_html_tag(name)
        && !matches!(
            name,
            b"svg" | b"math" | b"script" | b"title" | b"style" | b"template" | b"plaintext"
        )
}

fn closes_p_element(name: &[u8]) -> bool {
    matches!(
        name,
        b"address"
            | b"article"
            | b"aside"
            | b"blockquote"
            | b"center"
            | b"details"
            | b"dialog"
            | b"dir"
            | b"div"
            | b"dl"
            | b"fieldset"
            | b"figcaption"
            | b"figure"
            | b"footer"
            | b"header"
            | b"hgroup"
            | b"main"
            | b"menu"
            | b"nav"
            | b"ol"
            | b"p"
            | b"search"
            | b"section"
            | b"summary"
            | b"ul"
            | b"pre"
            | b"listing"
            | b"xmp"
    )
}

fn in_scope_index(
    open: &[HtmlOpen],
    kind: HtmlOpenKind,
    barrier: fn(HtmlOpenKind) -> bool,
) -> Option<usize> {
    for (index, entry) in open.iter().enumerate().rev() {
        if entry.kind == kind {
            return Some(index);
        }
        if barrier(entry.kind) {
            return None;
        }
    }
    None
}

fn in_scope(open: &[HtmlOpen], kind: HtmlOpenKind, barrier: fn(HtmlOpenKind) -> bool) -> bool {
    in_scope_index(open, kind, barrier).is_some()
}

fn in_scope_hash(open: &[HtmlOpen], hash: u64, barrier: fn(HtmlOpenKind) -> bool) -> Option<usize> {
    for (index, entry) in open.iter().enumerate().rev() {
        if entry.name_hash == hash {
            return Some(index);
        }
        if barrier(entry.kind) {
            return None;
        }
    }
    None
}

fn pop_implied_except(open: &mut Vec<HtmlOpen>, except: Option<HtmlOpenKind>) {
    while let Some(last) = open.last() {
        if last.kind.is_implied_end() && Some(last.kind) != except {
            open.pop();
        } else {
            break;
        }
    }
}

fn pop_until_kind(
    open: &mut Vec<HtmlOpen>,
    kind: HtmlOpenKind,
    barrier: fn(HtmlOpenKind) -> bool,
) -> bool {
    for index in (0..open.len()).rev() {
        if open[index].kind == kind {
            open.truncate(index);
            return true;
        }
        if barrier(open[index].kind) {
            return false;
        }
    }
    false
}

fn find_extra_special_target(
    open: &[HtmlOpen],
    can_close: fn(HtmlOpenKind) -> bool,
) -> Option<HtmlOpenKind> {
    for entry in open.iter().rev() {
        if can_close(entry.kind) {
            return Some(entry.kind);
        }
        if entry.kind.is_extra_special_barrier() {
            return None;
        }
    }
    None
}

fn is_li_kind(kind: HtmlOpenKind) -> bool {
    kind == HtmlOpenKind::Li
}

fn is_dd_dt_kind(kind: HtmlOpenKind) -> bool {
    matches!(kind, HtmlOpenKind::Dd | HtmlOpenKind::Dt)
}

fn close_p_in_button_scope(open: &mut Vec<HtmlOpen>) {
    if let Some(index) =
        in_scope_index(open, HtmlOpenKind::P, HtmlOpenKind::is_button_scope_barrier)
    {
        open.truncate(index);
    }
}

fn push_integration_html_start(open: &mut Vec<HtmlOpen>, name: &[u8]) {
    match name {
        b"li" | b"dd" | b"dt" => {
            let can_close = if name == b"li" {
                is_li_kind as fn(HtmlOpenKind) -> bool
            } else {
                is_dd_dt_kind as fn(HtmlOpenKind) -> bool
            };
            if let Some(target) = find_extra_special_target(open, can_close) {
                pop_until_kind(open, target, |_| false);
            }
            close_p_in_button_scope(open);
        }
        b"p" => close_p_in_button_scope(open),
        b"h1" | b"h2" | b"h3" | b"h4" | b"h5" | b"h6" => {
            close_p_in_button_scope(open);
            if open
                .last()
                .is_some_and(|entry| entry.kind == HtmlOpenKind::Heading)
            {
                open.pop();
            }
        }
        b"button" => {
            if let Some(index) = in_scope_index(
                open,
                HtmlOpenKind::Button,
                HtmlOpenKind::is_default_scope_barrier,
            ) {
                open.truncate(index);
            }
        }
        b"a" => {
            if let Some(index) = open.iter().rposition(|entry| entry.kind == HtmlOpenKind::A) {
                open.remove(index);
            }
        }
        b"nobr" => {
            if let Some(index) = open
                .iter()
                .rposition(|entry| entry.kind == HtmlOpenKind::Nobr)
            {
                open.remove(index);
            }
        }
        b"option" => {
            if in_scope(
                open,
                HtmlOpenKind::Select,
                HtmlOpenKind::is_default_scope_barrier,
            ) {
                pop_implied_except(open, Some(HtmlOpenKind::Optgroup));
            } else if open
                .last()
                .is_some_and(|entry| entry.kind == HtmlOpenKind::Option)
            {
                open.pop();
            }
        }
        b"optgroup" => {
            if in_scope(
                open,
                HtmlOpenKind::Select,
                HtmlOpenKind::is_default_scope_barrier,
            ) {
                pop_implied_except(open, None);
            } else if open
                .last()
                .is_some_and(|entry| entry.kind == HtmlOpenKind::Option)
            {
                open.pop();
            }
        }
        b"rb" | b"rtc" => {
            if in_scope(
                open,
                HtmlOpenKind::Ruby,
                HtmlOpenKind::is_default_scope_barrier,
            ) {
                pop_implied_except(open, None);
            }
        }
        b"rt" | b"rp" => {
            if in_scope(
                open,
                HtmlOpenKind::Ruby,
                HtmlOpenKind::is_default_scope_barrier,
            ) {
                pop_implied_except(open, Some(HtmlOpenKind::Rtc));
            }
        }
        b"select" => {
            if in_scope(
                open,
                HtmlOpenKind::Select,
                HtmlOpenKind::is_default_scope_barrier,
            ) {
                pop_until_kind(
                    open,
                    HtmlOpenKind::Select,
                    HtmlOpenKind::is_default_scope_barrier,
                );
                return;
            }
        }
        b"input" => {
            if in_scope(
                open,
                HtmlOpenKind::Select,
                HtmlOpenKind::is_default_scope_barrier,
            ) {
                pop_until_kind(
                    open,
                    HtmlOpenKind::Select,
                    HtmlOpenKind::is_default_scope_barrier,
                );
            }
            return;
        }
        b"hr" => {
            close_p_in_button_scope(open);
            if in_scope(
                open,
                HtmlOpenKind::Select,
                HtmlOpenKind::is_default_scope_barrier,
            ) {
                pop_implied_except(open, None);
            }
            return;
        }
        b"form" => {
            if in_scope(
                open,
                HtmlOpenKind::Form,
                HtmlOpenKind::is_default_scope_barrier,
            ) {
                return;
            }
            close_p_in_button_scope(open);
        }
        b"table" => close_p_in_button_scope(open),
        b"tr" | b"td" | b"th" | b"tbody" | b"tfoot" | b"thead" | b"caption" | b"colgroup"
        | b"col" => {
            if let Some(index) = open
                .iter()
                .rposition(|entry| entry.kind == HtmlOpenKind::Table)
            {
                open.truncate(index + 1);
            }
            return;
        }
        b"plaintext" => {
            close_p_in_button_scope(open);
            return;
        }
        _ if closes_p_element(name) => close_p_in_button_scope(open),
        _ => {}
    }
    if counts_html_depth(name) {
        open.push(HtmlOpen::new(name));
    }
}

fn close_integration_html_end(open: &mut Vec<HtmlOpen>, name: &[u8]) {
    if matches!(name, b"body" | b"html" | b"head" | b"br") {
        return;
    }
    if matches!(
        name,
        b"td" | b"th" | b"tr" | b"tbody" | b"tfoot" | b"thead" | b"caption" | b"colgroup" | b"col"
    ) {
        if let Some(index) = open
            .iter()
            .rposition(|entry| entry.kind == HtmlOpenKind::Table)
        {
            open.truncate(index + 1);
        }
        return;
    }
    let kind = html_open_kind(name);
    let hash = html_name_hash(name);
    match name {
        b"p" => {
            if let Some(index) =
                in_scope_index(open, HtmlOpenKind::P, HtmlOpenKind::is_button_scope_barrier)
            {
                open.truncate(index);
            }
        }
        b"li" => {
            if let Some(index) = in_scope_index(
                open,
                HtmlOpenKind::Li,
                HtmlOpenKind::is_list_item_scope_barrier,
            ) {
                open.truncate(index);
            }
        }
        b"dd" | b"dt" => {
            if let Some(index) = in_scope_index(open, kind, HtmlOpenKind::is_default_scope_barrier)
            {
                open.truncate(index);
            }
        }
        b"h1" | b"h2" | b"h3" | b"h4" | b"h5" | b"h6" => {
            if let Some(index) = in_scope_index(
                open,
                HtmlOpenKind::Heading,
                HtmlOpenKind::is_default_scope_barrier,
            ) {
                open.truncate(index);
            }
        }
        _ => {
            if let Some(index) = in_scope_hash(open, hash, HtmlOpenKind::is_default_scope_barrier) {
                open.truncate(index);
            }
        }
    }
}

fn is_non_stacking_html_tag(name: &[u8]) -> bool {
    matches!(
        name,
        b"area"
            | b"base"
            | b"basefont"
            | b"bgsound"
            | b"body"
            | b"br"
            | b"caption"
            | b"col"
            | b"colgroup"
            | b"embed"
            | b"frame"
            | b"head"
            | b"hr"
            | b"html"
            | b"image"
            | b"img"
            | b"input"
            | b"keygen"
            | b"link"
            | b"meta"
            | b"param"
            | b"source"
            | b"tbody"
            | b"td"
            | b"tfoot"
            | b"th"
            | b"thead"
            | b"tr"
            | b"track"
            | b"wbr"
    )
}

/// The open HTML element stack inside one foreign-content integration point.
#[derive(Clone)]
pub(super) struct IntegrationHtml {
    open: Vec<HtmlOpen>,
}

impl IntegrationHtml {
    pub(super) fn new() -> Self {
        Self { open: Vec::new() }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    pub(super) fn push_start(&mut self, name: &[u8], html_rules: bool) {
        if html_rules {
            push_integration_html_start(&mut self.open, name);
        } else if counts_html_depth(name) {
            self.open.push(HtmlOpen::new(name));
        }
    }

    pub(super) fn close_end(&mut self, name: &[u8], html_rules: bool) {
        if html_rules {
            close_integration_html_end(&mut self.open, name);
        } else if counts_html_depth(name) {
            self.open.pop();
        }
    }
}
