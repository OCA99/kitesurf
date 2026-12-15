// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Tracks open HTML elements inside foreign-content integration points.

use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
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
    DefaultScopeBarrier,
    Other,
}

const KIND_COUNT: usize = HtmlOpenKind::Other as usize + 1;

impl HtmlOpenKind {
    fn index(self) -> usize {
        self as usize
    }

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
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Barrier {
    None,
    Default,
    Button,
    ListItem,
    ExtraSpecial,
}

fn barrier_kinds(barrier: Barrier) -> &'static [HtmlOpenKind] {
    const DEFAULT: &[HtmlOpenKind] = &[
        HtmlOpenKind::Table,
        HtmlOpenKind::Select,
        HtmlOpenKind::DefaultScopeBarrier,
    ];
    const BUTTON: &[HtmlOpenKind] = &[
        HtmlOpenKind::Table,
        HtmlOpenKind::Select,
        HtmlOpenKind::DefaultScopeBarrier,
        HtmlOpenKind::Button,
    ];
    const LIST_ITEM: &[HtmlOpenKind] = &[
        HtmlOpenKind::Table,
        HtmlOpenKind::Select,
        HtmlOpenKind::DefaultScopeBarrier,
        HtmlOpenKind::List,
    ];
    const EXTRA_SPECIAL: &[HtmlOpenKind] = &[
        HtmlOpenKind::List,
        HtmlOpenKind::Table,
        HtmlOpenKind::Form,
        HtmlOpenKind::Heading,
        HtmlOpenKind::Button,
        HtmlOpenKind::Select,
        HtmlOpenKind::PreListing,
        HtmlOpenKind::ScopeBarrier,
        HtmlOpenKind::DefaultScopeBarrier,
        HtmlOpenKind::Dd,
        HtmlOpenKind::Dt,
        HtmlOpenKind::Li,
    ];
    match barrier {
        Barrier::None => &[],
        Barrier::Default => DEFAULT,
        Barrier::Button => BUTTON,
        Barrier::ListItem => LIST_ITEM,
        Barrier::ExtraSpecial => EXTRA_SPECIAL,
    }
}

const LI_TARGETS: [HtmlOpenKind; 1] = [HtmlOpenKind::Li];
const DD_DT_TARGETS: [HtmlOpenKind; 2] = [HtmlOpenKind::Dd, HtmlOpenKind::Dt];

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
        b"applet" | b"caption" | b"html" | b"marquee" | b"object" | b"td" | b"template" | b"th" => {
            HtmlOpenKind::DefaultScopeBarrier
        }
        b"article" | b"aside" | b"blockquote" | b"center" | b"details" | b"dialog" | b"dir"
        | b"dl" | b"fieldset" | b"figcaption" | b"figure" | b"footer" | b"header" | b"hgroup"
        | b"main" | b"menu" | b"nav" | b"search" | b"section" | b"summary" | b"iframe"
        | b"textarea" | b"noscript" | b"noembed" | b"noframes" => HtmlOpenKind::ScopeBarrier,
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
    kind_positions: [Vec<usize>; KIND_COUNT],
    hash_positions: HashMap<u64, Vec<usize>>,
}

impl IntegrationHtml {
    pub(super) fn new() -> Self {
        Self {
            open: Vec::new(),
            kind_positions: std::array::from_fn(|_| Vec::new()),
            hash_positions: HashMap::new(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    pub(super) fn len(&self) -> usize {
        self.open.len()
    }

    pub(super) fn clear(&mut self) {
        self.truncate(0);
    }

    pub(super) fn truncate(&mut self, len: usize) {
        while self.open.len() > len {
            self.pop_open();
        }
    }

    pub(super) fn push_start(&mut self, name: &[u8], html_rules: bool) {
        if html_rules {
            self.push_integration_html_start(name);
        } else if counts_html_depth(name) {
            self.push_open(HtmlOpen::new(name));
        }
    }

    pub(super) fn push_template_barrier(&mut self) {
        self.push_open(HtmlOpen::new(b"template"));
    }

    pub(super) fn close_end(&mut self, name: &[u8], html_rules: bool) {
        if html_rules {
            self.close_integration_html_end(name);
        } else if counts_html_depth(name) {
            self.pop_open();
        }
    }

    fn push_open(&mut self, entry: HtmlOpen) {
        let index = self.open.len();
        self.kind_positions[entry.kind.index()].push(index);
        self.hash_positions
            .entry(entry.name_hash)
            .or_default()
            .push(index);
        self.open.push(entry);
    }

    fn pop_open(&mut self) -> Option<HtmlOpen> {
        let entry = self.open.pop()?;
        let index = self.open.len();
        let kind_stack = &mut self.kind_positions[entry.kind.index()];
        debug_assert_eq!(kind_stack.last(), Some(&index));
        kind_stack.pop();
        let mut remove_hash = false;
        if let Some(hash_stack) = self.hash_positions.get_mut(&entry.name_hash) {
            debug_assert_eq!(hash_stack.last(), Some(&index));
            hash_stack.pop();
            remove_hash = hash_stack.is_empty();
        }
        if remove_hash {
            self.hash_positions.remove(&entry.name_hash);
        }
        Some(entry)
    }

    fn remove(&mut self, index: usize) {
        if index >= self.open.len() {
            return;
        }
        let removed = self.open.remove(index);
        self.remove_position(removed.kind, index);
        self.remove_hash_position(removed.name_hash, index);
        for (offset, entry) in self.open[index..].iter().enumerate() {
            let old_index = index + offset + 1;
            let new_index = index + offset;
            let kind_stack = &mut self.kind_positions[entry.kind.index()];
            if let Ok(slot) = kind_stack.binary_search(&old_index) {
                kind_stack[slot] = new_index;
            }
            if let Some(hash_stack) = self.hash_positions.get_mut(&entry.name_hash) {
                if let Ok(slot) = hash_stack.binary_search(&old_index) {
                    hash_stack[slot] = new_index;
                }
            }
        }
    }

    fn remove_position(&mut self, kind: HtmlOpenKind, index: usize) {
        let stack = &mut self.kind_positions[kind.index()];
        if let Ok(slot) = stack.binary_search(&index) {
            stack.remove(slot);
        }
    }

    fn remove_hash_position(&mut self, hash: u64, index: usize) {
        let mut remove_hash = false;
        if let Some(stack) = self.hash_positions.get_mut(&hash) {
            if let Ok(slot) = stack.binary_search(&index) {
                stack.remove(slot);
            }
            remove_hash = stack.is_empty();
        }
        if remove_hash {
            self.hash_positions.remove(&hash);
        }
    }

    fn kind_top(&self, kind: HtmlOpenKind) -> Option<usize> {
        self.kind_positions[kind.index()].last().copied()
    }

    fn hash_top(&self, hash: u64) -> Option<usize> {
        self.hash_positions
            .get(&hash)
            .and_then(|stack| stack.last().copied())
    }

    fn barrier_top(&self, barrier: Barrier) -> Option<usize> {
        let mut top: Option<usize> = None;
        for &kind in barrier_kinds(barrier) {
            if let Some(&index) = self.kind_positions[kind.index()].last() {
                top = Some(match top {
                    Some(current) => current.max(index),
                    None => index,
                });
            }
        }
        top
    }

    fn in_scope_index(&self, kind: HtmlOpenKind, barrier: Barrier) -> Option<usize> {
        let index = self.kind_top(kind)?;
        match self.barrier_top(barrier) {
            Some(barrier_index) if index < barrier_index => None,
            _ => Some(index),
        }
    }

    fn in_scope(&self, kind: HtmlOpenKind, barrier: Barrier) -> bool {
        self.in_scope_index(kind, barrier).is_some()
    }

    fn in_scope_hash(&self, hash: u64, barrier: Barrier) -> Option<usize> {
        let index = self.hash_top(hash)?;
        match self.barrier_top(barrier) {
            Some(barrier_index) if index < barrier_index => None,
            _ => Some(index),
        }
    }

    fn pop_implied_except(&mut self, except: Option<HtmlOpenKind>) {
        loop {
            let should_pop = match self.open.last() {
                Some(last) => last.kind.is_implied_end() && Some(last.kind) != except,
                None => false,
            };
            if !should_pop {
                break;
            }
            self.pop_open();
        }
    }

    fn pop_until_kind(&mut self, kind: HtmlOpenKind, barrier: Barrier) -> bool {
        if let Some(index) = self.in_scope_index(kind, barrier) {
            self.truncate(index);
            true
        } else {
            false
        }
    }

    fn find_extra_special_target(&self, targets: &[HtmlOpenKind]) -> Option<HtmlOpenKind> {
        let mut index: Option<usize> = None;
        for &kind in targets {
            if let Some(target_index) = self.kind_top(kind) {
                index = Some(match index {
                    Some(current) => current.max(target_index),
                    None => target_index,
                });
            }
        }
        let index = index?;
        match self.barrier_top(Barrier::ExtraSpecial) {
            Some(barrier_index) if index < barrier_index => None,
            _ => Some(self.open[index].kind),
        }
    }

    fn close_p_in_button_scope(&mut self) {
        if let Some(index) = self.in_scope_index(HtmlOpenKind::P, Barrier::Button) {
            self.truncate(index);
        }
    }

    fn push_integration_html_start(&mut self, name: &[u8]) {
        match name {
            b"li" | b"dd" | b"dt" => {
                let targets = if name == b"li" {
                    &LI_TARGETS[..]
                } else {
                    &DD_DT_TARGETS[..]
                };
                if let Some(target) = self.find_extra_special_target(targets) {
                    self.pop_until_kind(target, Barrier::None);
                }
                self.close_p_in_button_scope();
            }
            b"p" => self.close_p_in_button_scope(),
            b"h1" | b"h2" | b"h3" | b"h4" | b"h5" | b"h6" => {
                self.close_p_in_button_scope();
                if self
                    .open
                    .last()
                    .is_some_and(|entry| entry.kind == HtmlOpenKind::Heading)
                {
                    self.pop_open();
                }
            }
            b"button" => {
                if let Some(index) = self.in_scope_index(HtmlOpenKind::Button, Barrier::Default) {
                    self.truncate(index);
                }
            }
            b"a" => {
                if let Some(index) = self.kind_top(HtmlOpenKind::A) {
                    self.remove(index);
                }
            }
            b"nobr" => {
                if let Some(index) = self.kind_top(HtmlOpenKind::Nobr) {
                    self.remove(index);
                }
            }
            b"option" => {
                if self.in_scope(HtmlOpenKind::Select, Barrier::Default) {
                    self.pop_implied_except(Some(HtmlOpenKind::Optgroup));
                } else if self
                    .open
                    .last()
                    .is_some_and(|entry| entry.kind == HtmlOpenKind::Option)
                {
                    self.pop_open();
                }
            }
            b"optgroup" => {
                if self.in_scope(HtmlOpenKind::Select, Barrier::Default) {
                    self.pop_implied_except(None);
                } else if self
                    .open
                    .last()
                    .is_some_and(|entry| entry.kind == HtmlOpenKind::Option)
                {
                    self.pop_open();
                }
            }
            b"rb" | b"rtc" => {
                if self.in_scope(HtmlOpenKind::Ruby, Barrier::Default) {
                    self.pop_implied_except(None);
                }
            }
            b"rt" | b"rp" => {
                if self.in_scope(HtmlOpenKind::Ruby, Barrier::Default) {
                    self.pop_implied_except(Some(HtmlOpenKind::Rtc));
                }
            }
            b"select" => {
                if self.in_scope(HtmlOpenKind::Select, Barrier::Default) {
                    self.pop_until_kind(HtmlOpenKind::Select, Barrier::Default);
                }
            }
            b"input" => {
                if self.in_scope(HtmlOpenKind::Select, Barrier::Default) {
                    self.pop_until_kind(HtmlOpenKind::Select, Barrier::Default);
                }
                return;
            }
            b"hr" => {
                self.close_p_in_button_scope();
                if self.in_scope(HtmlOpenKind::Select, Barrier::Default) {
                    self.pop_implied_except(None);
                }
                return;
            }
            b"form" => {
                if self.in_scope(HtmlOpenKind::Form, Barrier::Default) {
                    return;
                }
                self.close_p_in_button_scope();
            }
            b"table" => self.close_p_in_button_scope(),
            b"tr" | b"td" | b"th" | b"tbody" | b"tfoot" | b"thead" | b"caption" | b"colgroup"
            | b"col" => {
                if let Some(index) = self.kind_top(HtmlOpenKind::Table) {
                    self.truncate(index + 1);
                }
                return;
            }
            b"plaintext" => {
                self.close_p_in_button_scope();
                return;
            }
            _ if closes_p_element(name) => self.close_p_in_button_scope(),
            _ => {}
        }
        if counts_html_depth(name) {
            self.push_open(HtmlOpen::new(name));
        }
    }

    fn close_integration_html_end(&mut self, name: &[u8]) {
        if matches!(name, b"body" | b"html" | b"head" | b"br") {
            return;
        }
        if matches!(
            name,
            b"td"
                | b"th"
                | b"tr"
                | b"tbody"
                | b"tfoot"
                | b"thead"
                | b"caption"
                | b"colgroup"
                | b"col"
        ) {
            if let Some(index) = self.kind_top(HtmlOpenKind::Table) {
                self.truncate(index + 1);
            }
            return;
        }
        let kind = html_open_kind(name);
        let hash = html_name_hash(name);
        match name {
            b"p" => {
                if let Some(index) = self.in_scope_index(HtmlOpenKind::P, Barrier::Button) {
                    self.truncate(index);
                }
            }
            b"li" => {
                if let Some(index) = self.in_scope_index(HtmlOpenKind::Li, Barrier::ListItem) {
                    self.truncate(index);
                }
            }
            b"dd" | b"dt" => {
                if let Some(index) = self.in_scope_index(kind, Barrier::Default) {
                    self.truncate(index);
                }
            }
            b"form" => {
                if let Some(index) = self.in_scope_index(HtmlOpenKind::Form, Barrier::Default) {
                    self.remove(index);
                }
            }
            b"h1" | b"h2" | b"h3" | b"h4" | b"h5" | b"h6" => {
                if let Some(index) = self.in_scope_index(HtmlOpenKind::Heading, Barrier::Default) {
                    self.truncate(index);
                }
            }
            _ => {
                if let Some(index) = self.in_scope_hash(hash, Barrier::Default) {
                    self.truncate(index);
                }
            }
        }
    }
}
