// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! Issue #32 regex natives: `re-pattern` compiles (or passes a
//! `Pattern` through); `re-find` / `re-matches` / `re-seq` match
//! over the `Value::Regex` source with JVM result shapes (a bare
//! string vs a group vector, nil holes, `re-seq` nil-on-no-match).
//! Oracle: the alpha10 `clojure.core` sources (`re-matcher` casts,
//! `re-groups` shapes); the `regex` crate rejects look-around at
//! compile time (a documented divergence surfacing as
//! `PatternSyntaxException`, like the JVM) — except in `split`,
//! which evaluates pure-boundary patterns (top-level `|` of
//! single-atom look-around runs, #205 natural-sort) with a
//! boundary scanner.

use std::sync::Arc;

use clj_value::{
    Array, ArrayDesc, ArrayStore, BaseType, SeqKind, SplitVecValue, ThrowClass, Value, Vector,
};
use regex::Regex;

use crate::core::cce_err;
use crate::error::NativeError;
use crate::eval::Evaluator;
use crate::lazy::realized_value;
use crate::ns::{NativeFnPtr, check_arity};

/// The §N regex natives installed into `clojure.core` by
/// [`boot`](crate::ns::boot).
pub(crate) const RE_NATIVES: &[(&str, NativeFnPtr)] = &[
    ("re-pattern", native_re_pattern),
    ("re-find", native_re_find),
    ("re-matches", native_re_matches),
    ("re-seq", native_re_seq),
];

/// A `regex`-crate compile failure as the JVM's
/// `PatternSyntaxException` (the message is the crate report —
/// the JVM's own text is engine-specific).
fn pattern_syntax(err: regex::Error) -> NativeError {
    NativeError::new(ThrowClass::PatternSyntaxException, err.to_string())
}

/// Compile a pattern source (a stored `Pattern` source is always
/// compilable — only the reader mints `Value::Regex` — but a
/// stale value still reports `PatternSyntaxException`).
/// `\Q...\E` quotations translate first (the crate has no
/// quotation syntax — `Pattern/quote` output must compile).
pub(crate) fn compile_source(source: &str) -> Result<Arc<Regex>, NativeError> {
    compile_source_jdk(source).map(|(re, _)| re)
}

/// [`compile_source`] plus whether the pattern can match the empty
/// string (#273: only then does the JDK `find` order differ from the
/// crate's iterators, see [`crate::jdkmatch`]).
pub(crate) fn compile_source_jdk(source: &str) -> Result<(Arc<Regex>, bool), NativeError> {
    // Memoized per thread: a compile costs far more than the matches
    // one call runs (a `split` per input line recompiled its literal
    // every line). Handed out shared, never cloned: each `Regex`
    // clone starts an empty search-cache pool, so a clone per call
    // rebuilt the lazy DFA cache on every match. A full table
    // clears, bounding programs that mint patterns. Failures are not
    // cached (each use reports its own syntax error).
    thread_local! {
        static COMPILED: std::cell::RefCell<crate::env::FxHashMap<String, (Arc<Regex>, bool)>> =
            std::cell::RefCell::new(crate::env::FxHashMap::default());
    }
    if let Some(hit) = COMPILED.with(|c| c.borrow().get(source).cloned()) {
        return Ok(hit);
    }
    let unquoted = translate_quotations(source);
    let crate_source = ascii_classes(&unquoted);
    let re = Arc::new(Regex::new(&crate_source).map_err(pattern_syntax)?);
    let hit = (re, crate::jdkmatch::matches_empty(&crate_source));
    COMPILED.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= 256 {
            c.clear();
        }
        c.insert(source.to_owned(), hit.clone());
    });
    Ok(hit)
}

/// Compile a (quotation-free) Java pattern source with the JDK's
/// default ASCII semantics for the predefined classes (#271).
fn compile_java(source: &str) -> Result<Regex, NativeError> {
    Regex::new(&ascii_classes(source)).map_err(pattern_syntax)
}

/// Rewrite `\d \D \w \W \s \S \b \B` to their ASCII forms: the JDK
/// matches them over ASCII only (without `UNICODE_CHARACTER_CLASS`),
/// while the crate's defaults are Unicode, which also costs a large
/// class build per compile (#271: `\w` alone ~2.7M instructions).
/// Inside a bracket class a POSIX class (`[:digit:]`) replaces the
/// escape; outside, a bracketed one (`[[:digit:]]`) or an ASCII
/// boundary (`(?-u:\b)`). Other escapes pass through unchanged.
pub(crate) fn ascii_classes(source: &str) -> std::borrow::Cow<'_, str> {
    if !source.contains('\\') {
        return std::borrow::Cow::Borrowed(source);
    }
    let mut out = String::with_capacity(source.len() + 16);
    let mut depth = 0usize;
    let mut chars = source.chars().peekable();
    // True right after a class opener (`[` or `[^`): a `]` there is a
    // literal, like the crate reads it.
    let mut opened = false;
    while let Some(c) = chars.next() {
        let was_opened = std::mem::take(&mut opened);
        match c {
            '\\' => match chars.next() {
                Some(e) => out.push_str(&ascii_escape(e, depth > 0)),
                None => out.push('\\'),
            },
            '[' => {
                depth += 1;
                out.push('[');
                if chars.peek() == Some(&'^') {
                    out.push('^');
                    chars.next();
                }
                opened = true;
            }
            ']' if depth > 0 && !was_opened => {
                depth -= 1;
                out.push(']');
            }
            c => out.push(c),
        }
    }
    std::borrow::Cow::Owned(out)
}

/// One escape `\e` in ASCII form (see [`ascii_classes`]).
fn ascii_escape(e: char, in_class: bool) -> String {
    let posix = match e {
        'd' => "digit",
        'D' => "^digit",
        'w' => "word",
        'W' => "^word",
        's' => "space",
        'S' => "^space",
        'b' | 'B' if !in_class => return format!("(?-u:\\{e})"),
        _ => return format!("\\{e}"),
    };
    if in_class {
        format!("[:{posix}:]")
    } else {
        format!("[[:{posix}:]]")
    }
}

/// Translate `\Q...\E` quotation spans to escaped literals
/// (#205): the first `\E` closes (no nesting, like the JDK —
/// `quote` relies on it); an unclosed `\Q` quotes to the end;
/// a `\Q` behind an odd backslash run stays literal. A lone
/// `\E` passes through to the engine (which rejects it, like
/// the JDK).
pub(crate) fn translate_quotations(source: &str) -> std::borrow::Cow<'_, str> {
    if !source.contains("\\Q") {
        return std::borrow::Cow::Borrowed(source);
    }
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    let mut seg = 0;
    while i < bytes.len() {
        let opens = bytes[i] == b'\\'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'Q'
            && backslashes_before(bytes, i) % 2 == 0;
        if !opens {
            i += 1;
            continue;
        }
        out.push_str(&source[seg..i]);
        let lit = i + 2;
        match source[lit..].find("\\E") {
            Some(j) => {
                out.push_str(&regex::escape(&source[lit..lit + j]));
                i = lit + j + 2;
                seg = i;
            }
            None => {
                out.push_str(&regex::escape(&source[lit..]));
                seg = source.len();
                break;
            }
        }
    }
    out.push_str(&source[seg..]);
    std::borrow::Cow::Owned(out)
}

/// The backslash run immediately before `i` (quotation
/// openers behind an odd run are escaped literals).
fn backslashes_before(bytes: &[u8], i: usize) -> usize {
    let mut n = 0;
    let mut k = i;
    while k > 0 && bytes[k - 1] == b'\\' {
        n += 1;
        k -= 1;
    }
    n
}

/// A `re-find`/`re-matches`/`re-seq` pattern: a stored
/// `Pattern` only (a `String` is NOT coerced — the JVM casts,
/// oracle `refind-strpat`).
fn pattern_source(v: &Value) -> Result<&str, NativeError> {
    match v {
        Value::Regex(source) => Ok(source),
        other => Err(cce_err(other, "java.util.regex.Pattern")),
    }
}

/// A `re-find`/`re-matches`/`re-seq` subject: `String` text (nil
/// trips the `Matcher.find` NPE, anything else the
/// `CharSequence` cast — both oracle-verbatim).
fn match_text(v: &Value) -> Result<&str, NativeError> {
    match v {
        Value::Str(s) => Ok(s),
        Value::Nil => Err(NativeError::new(
            ThrowClass::NullPointerException,
            "Cannot invoke \"java.lang.CharSequence.length()\" because \"this.text\" is null"
                .to_owned(),
        )),
        other => Err(cce_err(other, "java.lang.CharSequence")),
    }
}

/// One `re-groups`: the whole match when the pattern holds no
/// groups, else the `[full g1 ...]` vector (nil for unmatched
/// groups, like `Matcher.group` returning null).
pub(crate) fn groups_value(caps: &regex::Captures<'_>) -> Value {
    if caps.len() == 1 {
        let text = caps.get(0).map_or("", |m| m.as_str());
        return Value::Str(Arc::from(text));
    }
    let mut items = Vec::with_capacity(caps.len());
    for i in 0..caps.len() {
        match caps.get(i) {
            Some(m) => items.push(Value::Str(Arc::from(m.as_str()))),
            None => items.push(Value::Nil),
        }
    }
    Value::Vector(Vector::from_vec(items))
}

fn is_plain_regex_char(c: char) -> bool {
    !matches!(
        c,
        '.' | '?' | '*' | '+' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\' | '^' | '$'
    )
}

fn single_plain_char(s: &str) -> Option<char> {
    let mut it = s.chars();
    let c = it.next()?;
    (it.next().is_none() && is_plain_regex_char(c)).then_some(c)
}

fn anchored_trim_replace<'a>(
    text: &'a str,
    rest: &'a str,
    replacement: &str,
    prefix: bool,
) -> std::borrow::Cow<'a, str> {
    if rest.len() == text.len() {
        std::borrow::Cow::Borrowed(text)
    } else if replacement.is_empty() {
        std::borrow::Cow::Borrowed(rest)
    } else if prefix {
        std::borrow::Cow::Owned(format!("{replacement}{rest}"))
    } else {
        std::borrow::Cow::Owned(format!("{rest}{replacement}"))
    }
}

/// `clojure.string/replace` over a pattern and a string replacement
/// (`Matcher.replaceAll`, JDK find order and template grammar, #273).
/// Fast path for simple anchored single-character repeats (`^c+`,
/// `c+$`) when the replacement has no `$` or `\` escapes; all other
/// patterns use the cached compiled [`Regex`].
pub(crate) fn replace_all_fast<'a>(
    source: &str,
    text: &'a str,
    replacement: &str,
) -> Result<std::borrow::Cow<'a, str>, NativeError> {
    if !replacement.contains('$') && !replacement.contains('\\') {
        if let Some(c) = source
            .strip_prefix('^')
            .and_then(|s| s.strip_suffix('+'))
            .and_then(single_plain_char)
        {
            return Ok(anchored_trim_replace(
                text,
                text.trim_start_matches(c),
                replacement,
                true,
            ));
        }
        if let Some(c) = source.strip_suffix("+$").and_then(single_plain_char) {
            return Ok(anchored_trim_replace(
                text,
                text.trim_end_matches(c),
                replacement,
                false,
            ));
        }
    }
    let (re, empty) = compile_source_jdk(source)?;
    crate::jdkmatch::replace(&re, empty, text, replacement, usize::MAX)
}

/// Split `text` around matches of the `source` pattern (the
/// JDK `Pattern.java#split` loop over `Matcher.find`'s order,
/// [`crate::jdkmatch::finds`]): a
/// zero-width match at the start yields no empty leader, no
/// match at all yields the whole input, a positive `limit` caps
/// the parts (the last keeps the remainder), `0` drops trailing
/// empties, negative keeps everything. Bad patterns report
/// `PatternSyntaxException` (the crate text, like `re-pattern`).
/// The running state of the JDK split loop (split out so each
/// half stays under the complexity ratchet).
struct SplitAcc<V: PieceVec> {
    /// The collected pieces (byte ranges or split spans).
    pieces: V,
    index: usize,
    count: i64,
}

/// A split-piece sink: `(start, end)` byte ranges, or the
/// `(start, len)` `u32` spans a [`SplitVecValue`] stores (built
/// directly, so a lazy split never materializes the wider range
/// vector first).
trait PieceVec: Default {
    fn push_piece(&mut self, start: usize, end: usize);
    fn pop_piece(&mut self);
    fn last_is_empty(&self) -> bool;
}

impl PieceVec for Vec<(usize, usize)> {
    fn push_piece(&mut self, start: usize, end: usize) {
        self.push((start, end));
    }
    fn pop_piece(&mut self) {
        self.pop();
    }
    fn last_is_empty(&self) -> bool {
        self.last().is_some_and(|&(start, end)| start == end)
    }
}

impl PieceVec for Vec<(u32, u32)> {
    fn push_piece(&mut self, start: usize, end: usize) {
        if self.len() == self.capacity() && self.capacity() >= 32 * 1024 {
            self.reserve_exact(self.capacity() / 2);
        }
        self.push((start as u32, (end - start) as u32));
    }
    fn pop_piece(&mut self) {
        self.pop();
    }
    fn last_is_empty(&self) -> bool {
        self.last().is_some_and(|&(_, len)| len == 0)
    }
}

/// One split-loop step over a match `(start, end)`: matches
/// before the cap push the text before them (a zero-width match
/// at the start yields no empty leader); once a positive limit
/// is reached, the next match pushes the remainder instead and
/// later matches are dead (the `count == cap` arm fires exactly
/// once).
fn split_step<V: PieceVec>(
    acc: &mut SplitAcc<V>,
    text: &str,
    m_start: usize,
    m_end: usize,
    limited: bool,
    cap: i64,
) {
    if !limited || acc.count < cap {
        let leader = acc.index == 0 && m_start == 0 && m_start == m_end;
        if !leader {
            acc.pieces.push_piece(acc.index, m_start);
            acc.index = m_end;
            acc.count += 1;
        }
    } else if acc.count == cap {
        acc.pieces.push_piece(acc.index, text.len());
        acc.index = m_end;
        acc.count += 1;
    }
}

/// Splits at or above this many pieces stay lazy: a
/// [`SplitVecValue`] of byte spans into the shared input instead
/// of one string allocation per piece.
const SPLIT_LAZY_MIN: usize = 32;

pub(crate) fn pattern_split(
    base: &Arc<str>,
    source: &str,
    limit: i32,
) -> Result<Value, NativeError> {
    // Spans build directly (`u32` pairs) whenever the text fits;
    // only a >4GB input takes the wider range vector.
    split_pieces(base, source, limit, base.len() <= u32::MAX as usize)
}

/// [`pattern_split`] with the representation chosen by the caller
/// (split out so tests can drive the range fallback directly).
fn split_pieces(
    base: &Arc<str>,
    source: &str,
    limit: i32,
    use_spans: bool,
) -> Result<Value, NativeError> {
    let text: &str = base;
    if use_spans && limit == 0 && text.len() >= 64 * 1024 {
        if let Some(split) = short_run_split(base, source) {
            return Ok(Value::Extension(Arc::new(split)));
        }
    }
    let spans = use_spans
        .then(|| pattern_pieces_vec::<Vec<(u32, u32)>>(text, source, limit))
        .transpose()?;
    match spans {
        Some(mut spans)
            if spans.len() >= SPLIT_LAZY_MIN || (spans.len() >= 2 && text.len() >= 4096) =>
        {
            spans.shrink_to_fit();
            Ok(Value::Extension(Arc::new(SplitVecValue::new(
                Arc::clone(base),
                Arc::new(spans),
            ))))
        }
        Some(spans) => Ok(Value::Vector(Vector::from_vec(materialize_spans(
            text, &spans,
        )))),
        None => Ok(Value::Vector(Vector::from_vec(materialize_ranges(
            text,
            &pattern_ranges(text, source, limit)?,
        )))),
    }
}

/// Maximal nonempty separator runs have no interior empty pieces. Keep
/// the leading empty, omit a trailing one, and use the ordinary split
/// loop for all-separator input (whose leader is also trailing).
fn short_run_split(base: &Arc<str>, source: &str) -> Option<SplitVecValue> {
    let kind @ CutKind::Run(_) = cut_kind(source)? else {
        return None;
    };
    let cuts = ByteCuts {
        bytes: base.as_bytes(),
        pos: 0,
        kind,
    };
    let n = base.len();
    let mut start = 0;
    let pieces = cuts
        .chain(std::iter::once((n, n)))
        .filter_map(|(end, next)| {
            let span = start..end;
            start = next;
            (span.start < n).then_some(span)
        });
    SplitVecValue::try_short(Arc::clone(base), pieces).filter(|sp| sp.len() >= SPLIT_LAZY_MIN)
}

/// The piece strings for `spans` into `text`.
fn materialize_spans(text: &str, spans: &[(u32, u32)]) -> Vec<Value> {
    spans
        .iter()
        .map(|&(start, len)| {
            let start = start as usize;
            clj_value::piece_value(&text[start..start + len as usize])
        })
        .collect()
}

/// The piece strings for `ranges` into `text`.
fn materialize_ranges(text: &str, ranges: &[(usize, usize)]) -> Vec<Value> {
    ranges
        .iter()
        .map(|&(start, end)| clj_value::piece_value(&text[start..end]))
        .collect()
}

/// JVM `String.split`/`Pattern.split`: the pieces as a `String[]`
/// (an `Object`-store array narrowed to `java.lang.String`, so
/// the class reads `[Ljava.lang.String;` and stores check).
pub(crate) fn pattern_split_array(
    text: &str,
    source: &str,
    limit: i32,
) -> Result<Value, NativeError> {
    let store = ArrayStore::Objs(pattern_pieces(text, source, limit)?);
    Ok(Value::Array(Array::new(
        ArrayDesc {
            base: BaseType::Object,
            dims: 1,
            component: Some(Arc::from("java.lang.String")),
        },
        store,
    )))
}

const WS_TR: u64 = (1 << b' ') | (1 << b'\t') | (1 << b'\n') | (1 << b'\r');
const WS_TRF: u64 = WS_TR | (1 << 0x0C);
const WS_ASCII: u64 = WS_TRF | (1 << 0x0B);

/// The hand-scanned split patterns (#226): the whitespace classes,
/// `\r?\n`, and `\|` the snippet suite splits input on. Each finds
/// exactly the crate's leftmost-first `find_iter` ranges, without
/// compiling (and faulting in) the regex engine.
#[derive(Clone, Copy)]
enum CutKind {
    /// A maximal run of bytes in an ASCII control/space mask.
    Run(u64),
    /// `\r?\n`.
    Newline,
    /// One literal byte.
    Byte(u8),
}

fn cut_kind(source: &str) -> Option<CutKind> {
    Some(match source {
        // `\s` is the JDK's ASCII class (see [`ascii_classes`]).
        r"\s+" => CutKind::Run(WS_ASCII),
        r"[ \t\n\r\f\x0B]+" => CutKind::Run(WS_ASCII),
        r"[ \t\n\r\f]+" => CutKind::Run(WS_TRF),
        r"[ \t\n\r]+" => CutKind::Run(WS_TR),
        r"[\x00-\x20]+" => CutKind::Run((1u64 << 0x21) - 1),
        r"\r?\n" => CutKind::Newline,
        r"\|" => CutKind::Byte(b'|'),
        _ => return None,
    })
}

fn in_mask(b: u8, mask: u64) -> bool {
    b <= 0x20 && mask & (1u64 << b) != 0
}

/// The match ranges of a [`CutKind`], streamed (no cut buffer).
struct ByteCuts<'a> {
    bytes: &'a [u8],
    pos: usize,
    kind: CutKind,
}

impl ByteCuts<'_> {
    /// The end of a match starting at `i`, if one does.
    fn match_end(&self, i: usize) -> Option<usize> {
        let b = self.bytes[i];
        match self.kind {
            CutKind::Run(mask) if in_mask(b, mask) => Some(
                i + 1
                    + self.bytes[i + 1..]
                        .iter()
                        .take_while(|&&c| in_mask(c, mask))
                        .count(),
            ),
            CutKind::Newline if b == b'\n' => Some(i + 1),
            CutKind::Newline if b == b'\r' && self.bytes.get(i + 1) == Some(&b'\n') => Some(i + 2),
            CutKind::Byte(c) if b == c => Some(i + 1),
            _ => None,
        }
    }
}

impl Iterator for ByteCuts<'_> {
    type Item = (usize, usize);

    fn next(&mut self) -> Option<(usize, usize)> {
        while self.pos < self.bytes.len() {
            let start = self.pos;
            if let Some(end) = self.match_end(start) {
                self.pos = end;
                return Some((start, end));
            }
            self.pos += 1;
        }
        None
    }
}

/// The split piece ranges (engine-agnostic — the `regex` crate
/// and the boundary scanner share the JDK loop in
/// [`split_ranges`]).
fn pattern_ranges(
    text: &str,
    source: &str,
    limit: i32,
) -> Result<Vec<(usize, usize)>, NativeError> {
    pattern_pieces_vec(text, source, limit)
}

/// The split pieces in the caller's representation (the dispatch
/// [`pattern_ranges`] documents).
fn pattern_pieces_vec<V: PieceVec>(text: &str, source: &str, limit: i32) -> Result<V, NativeError> {
    if let Some(kind) = cut_kind(source) {
        let cuts = ByteCuts {
            bytes: text.as_bytes(),
            pos: 0,
            kind,
        };
        return Ok(split_ranges(text, cuts, limit));
    }
    // Pure-boundary patterns never reach the crate (which cannot
    // compile look-around); anything else splits as before.
    if let Some(alts) = boundary_alternatives(source) {
        let cuts = boundary_cuts(text, &alts)?;
        return Ok(split_ranges(text, cuts, limit));
    }
    let (re, empty) = compile_source_jdk(source)?;
    Ok(split_ranges(
        text,
        crate::jdkmatch::finds(&re, empty, text).map(|m| (m.start(), m.end())),
        limit,
    ))
}

/// The split pieces as strings (for the `String[]` shape).
fn pattern_pieces(text: &str, source: &str, limit: i32) -> Result<Vec<Value>, NativeError> {
    let ranges = pattern_ranges(text, source, limit)?;
    Ok(materialize_ranges(text, &ranges))
}

/// Run the JDK split loop over byte ranges, collecting the piece
/// ranges (callers materialize them or keep them lazy).
fn split_ranges<V: PieceVec>(
    text: &str,
    cuts: impl IntoIterator<Item = (usize, usize)>,
    limit: i32,
) -> V {
    let limited = limit > 0;
    let cap = i64::from(limit) - 1;
    let mut acc = SplitAcc {
        pieces: V::default(),
        index: 0,
        count: 0,
    };
    for (start, end) in cuts {
        split_step(&mut acc, text, start, end, limited, cap);
    }
    if acc.index == 0 {
        let mut whole = V::default();
        whole.push_piece(0, text.len());
        return whole;
    }
    if !limited || acc.count < i64::from(limit) {
        acc.pieces.push_piece(acc.index, text.len());
    }
    if limit == 0 {
        while acc.pieces.last_is_empty() {
            acc.pieces.pop_piece();
        }
    }
    acc.pieces
}

/// A single-char boundary atom, kept as source so atom tests run
/// through the `regex` crate itself (Perl-class semantics stay
/// identical to the rest of the port by construction).
#[derive(Clone, Debug, PartialEq, Eq)]
struct BoundaryAtom {
    src: String,
}

/// One zero-width assertion: the side it inspects plus polarity.
#[derive(Clone, Debug)]
struct BoundaryAssert {
    behind: bool,
    negated: bool,
    atom: BoundaryAtom,
}

/// One top-level alternative: a conjunction of assertions (all
/// must hold at the boundary).
type BoundaryAlt = Vec<BoundaryAssert>;

/// Parse a pure-boundary pattern (`None` when the pattern is not
/// one — the caller falls through to the `regex` crate, which
/// reports its own `PatternSyntaxException` for look-around it
/// cannot compile). Supported: top-level `|` of assertion runs
/// over single atoms (`\d\D\s\S\w\W`, `.`, literals, simple
/// escapes). Unsupported (honest fallthrough): character
/// classes, groups, anchors, flags, multi-char assertion bodies,
/// alternation inside assertions, quantified assertions.
fn boundary_alternatives(source: &str) -> Option<Vec<BoundaryAlt>> {
    if !source.contains("(?") {
        return None;
    }
    let bytes = source.as_bytes();
    let mut alts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i = i.saturating_add(2).min(bytes.len()),
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = depth.checked_sub(1)?;
                i += 1;
            }
            b'|' if depth == 0 => {
                alts.push(&source[start..i]);
                start = i + 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    if depth != 0 {
        return None;
    }
    alts.push(&source[start..]);
    alts.into_iter().map(boundary_alt).collect()
}

/// Parse one alternative: a non-empty run of assertions.
fn boundary_alt(alt: &str) -> Option<BoundaryAlt> {
    if alt.is_empty() {
        return None;
    }
    let mut asserts = Vec::new();
    let mut rest = alt;
    while !rest.is_empty() {
        let (assert, tail) = boundary_assert(rest)?;
        asserts.push(assert);
        rest = tail;
    }
    Some(asserts)
}

/// Parse one assertion (`(?<=A)`/`(?<!A)`/`(?=A)`/`(?!A)` with a
/// single atom `A`), answering the rest past `)` (`None` for
/// anything else, including quantified assertions).
fn boundary_assert(s: &str) -> Option<(BoundaryAssert, &str)> {
    // Peel `(?`, the optional `<`, then `=`/`!` (openers run
    // three to four bytes, so lengths stay derived).
    let rest = s.strip_prefix("(?")?;
    let (behind, rest) = match rest.strip_prefix('<') {
        Some(rest) => (true, rest),
        None => (false, rest),
    };
    let (negated, after) = match rest.chars().next() {
        Some('=') => (false, &rest[1..]),
        Some('!') => (true, &rest[1..]),
        _ => return None,
    };
    let (atom, after) = boundary_atom(after)?;
    let after = after.strip_prefix(')')?;
    if let Some(c) = after.chars().next() {
        if matches!(c, '*' | '+' | '?' | '{') {
            return None;
        }
    }
    Some((
        BoundaryAssert {
            behind,
            negated,
            atom,
        },
        after,
    ))
}

/// Parse one atom: a Perl class, `.`, a simple escape, or a bare
/// literal (structural chars decline — classes, groups, and
/// alternation inside assertions stay unsupported).
fn boundary_atom(s: &str) -> Option<(BoundaryAtom, &str)> {
    let mut chars = s.chars();
    let c = chars.next()?;
    if c == '\\' {
        let e = chars.next()?;
        let src = match e {
            'd' | 'D' | 's' | 'S' | 'w' | 'W' => format!("\\{e}"),
            'n' => "\n".to_owned(),
            't' => "\t".to_owned(),
            'r' => "\r".to_owned(),
            'f' => "\u{C}".to_owned(),
            '0' => "\0".to_owned(),
            '\\' | '.' | '|' | '(' | ')' | '[' | ']' | '*' | '+' | '?' | '{' | '}' | '^' | '$' => {
                regex::escape(&e.to_string())
            }
            _ => return None,
        };
        return Some((BoundaryAtom { src }, &s[c.len_utf8() + e.len_utf8()..]));
    }
    if c == '.' {
        return Some((
            BoundaryAtom {
                src: ".".to_owned(),
            },
            &s[1..],
        ));
    }
    if matches!(
        c,
        '(' | ')' | '[' | ']' | '|' | '*' | '+' | '?' | '{' | '}' | '^' | '$'
    ) {
        return None;
    }
    let end = c.len_utf8();
    Some((
        BoundaryAtom {
            src: regex::escape(&s[..end]),
        },
        &s[end..],
    ))
}

/// Evaluate boundary alternatives over `text`, answering the
/// matching (empty) byte ranges in order. Each distinct atom
/// compiles once (`^(?:atom)$`); a boundary matches when some
/// alternative's every assertion holds (absent sides fail
/// positives and pass negatives, like the JDK).
fn boundary_cuts(text: &str, alts: &[BoundaryAlt]) -> Result<Vec<(usize, usize)>, NativeError> {
    let atoms = compile_boundary_atoms(alts)?;
    let chars: Vec<char> = text.chars().collect();
    let bytes: Vec<usize> = text.char_indices().map(|(b, _)| b).collect();
    let mut cuts = Vec::new();
    for i in 0..=chars.len() {
        let left = if i > 0 { Some(chars[i - 1]) } else { None };
        let right = chars.get(i).copied();
        if boundary_matched(&atoms, alts, left, right) {
            let b = bytes.get(i).copied().unwrap_or(text.len());
            cuts.push((b, b));
        }
    }
    Ok(cuts)
}

/// Compile each distinct boundary atom once (split from
/// [`boundary_cuts`] for the complexity budget).
fn compile_boundary_atoms(alts: &[BoundaryAlt]) -> Result<Vec<(String, Regex)>, NativeError> {
    let mut atoms: Vec<(String, Regex)> = Vec::new();
    for alt in alts {
        for a in alt {
            if !atoms.iter().any(|(s, _)| s == &a.atom.src) {
                let re = compile_java(&format!("^(?:{})$", a.atom.src))?;
                atoms.push((a.atom.src.clone(), re));
            }
        }
    }
    Ok(atoms)
}

/// Test one char against a compiled atom (split from
/// [`boundary_cuts`] for the complexity budget).
fn boundary_atom_test(atoms: &[(String, Regex)], src: &str, c: char) -> bool {
    let re = atoms
        .iter()
        .find(|(s, _)| s == src)
        .map(|(_, r)| r)
        .expect("atom compiled above");
    let mut buf = [0u8; 4];
    re.is_match(c.encode_utf8(&mut buf))
}

/// Whether some alternative's every assertion holds at a
/// boundary (split from [`boundary_cuts`] for the complexity
/// budget).
fn boundary_matched(
    atoms: &[(String, Regex)],
    alts: &[BoundaryAlt],
    left: Option<char>,
    right: Option<char>,
) -> bool {
    alts.iter()
        .any(|alt| boundary_alt_holds(atoms, alt, left, right))
}

/// Whether one alternative's every assertion holds (split from
/// [`boundary_cuts`] for the complexity budget).
fn boundary_alt_holds(
    atoms: &[(String, Regex)],
    alt: &BoundaryAlt,
    left: Option<char>,
    right: Option<char>,
) -> bool {
    alt.iter()
        .all(|a| boundary_assert_holds(atoms, a, left, right))
}

/// Whether one assertion holds (absent sides fail positives
/// and pass negatives, like the JDK — split from
/// [`boundary_cuts`] for the complexity budget).
fn boundary_assert_holds(
    atoms: &[(String, Regex)],
    a: &BoundaryAssert,
    left: Option<char>,
    right: Option<char>,
) -> bool {
    let c = if a.behind { left } else { right };
    match c {
        None => a.negated,
        Some(c) => boundary_atom_test(atoms, &a.atom.src, c) != a.negated,
    }
}

/// `re-pattern`: a `Pattern` passes through, a `String` compiles;
/// anything else fails the `String` cast (oracle `repat-long`:
/// the JVM compiles the `String` argument, so a `Long` fails
/// against `String`, not `Pattern`).
fn native_re_pattern(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/re-pattern", args, &[1])?;
    match &args[0] {
        Value::Regex(_) => Ok(args[0].clone()),
        Value::Str(s) => {
            compile_source(s)?;
            Ok(Value::Regex(Arc::clone(s)))
        }
        other => Err(cce_err(other, "java.lang.String")),
    }
}

/// `re-find`: the next match (`re-groups` shape, nil on no
/// match). The 1-arity takes a `Matcher`: an S12 handle advances
/// (owner-ACKED companion arm, issue #54); every other argument
/// fails the `Matcher` cast exactly like the JVM (oracles
/// `refind-arity`, `re-r2b`).
fn native_re_find(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/re-find", args, &[1, 2])?;
    if args.len() == 1 {
        if let Some(found) = crate::collmisc::match_handle_find(&args[0]) {
            return found;
        }
        return Err(cce_err(&args[0], "java.util.regex.Matcher"));
    }
    let re = compile_source(pattern_source(&args[0])?)?;
    let text = match_text(&args[1])?;
    Ok(match re.captures(text) {
        Some(caps) => groups_value(&caps),
        None => Value::Nil,
    })
}

/// The `re-matches` full-match anchor: the source wrapped so a
/// top-level `|` cannot escape the match (`\A(?:src)\z`, per the
/// slice contract).
fn anchored(source: &str) -> String {
    format!("\\A(?:{source})\\z")
}

pub(crate) fn fast_re_matches(source: &str, text: &str) -> Option<bool> {
    match source {
        "[+-]?[0-9]+" => Some(match_int_digits(text.as_bytes(), true, usize::MAX)),
        "-?[0-9]+" => Some(match_int_digits(text.as_bytes(), false, usize::MAX)),
        "[+-]?[0-9]{1,18}" => Some(match_int_digits(text.as_bytes(), true, 18)),
        _ => None,
    }
}

fn match_int_digits(bytes: &[u8], allow_plus: bool, max_digits: usize) -> bool {
    let rest = match bytes.first() {
        Some(b'-') => &bytes[1..],
        Some(b'+') if allow_plus => &bytes[1..],
        _ => bytes,
    };
    !rest.is_empty() && rest.len() <= max_digits && rest.iter().all(u8::is_ascii_digit)
}

pub(crate) fn re_matches_2(pat: &Value, subj: &Value) -> Result<Value, NativeError> {
    let source = pattern_source(pat)?;
    let text = match_text(subj)?;
    if let Some(matched) = fast_re_matches(source, text) {
        return Ok(if matched { subj.clone() } else { Value::Nil });
    }
    let re = compile_source(&anchored(source))?;
    Ok(match re.captures(text) {
        Some(caps) => groups_value(&caps),
        None => Value::Nil,
    })
}

/// `re-matches`: the whole string must match (`re-groups`
/// shape, nil otherwise).
fn native_re_matches(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/re-matches", args, &[2])?;
    re_matches_2(&args[0], &args[1])
}

/// `re-seq`: successive `find` results (`re-groups` each — a
/// `Cons` like the JVM's, nil when nothing matches at all).
fn native_re_seq(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/re-seq", args, &[2])?;
    let (re, empty) = compile_source_jdk(pattern_source(&args[0])?)?;
    let text = match_text(&args[1])?;
    let items: Vec<Value> = crate::jdkmatch::capture_finds(&re, empty, text)
        .map(|caps| groups_value(&caps))
        .collect();
    if items.is_empty() {
        Ok(Value::Nil)
    } else {
        Ok(realized_value(items, false, false, false, SeqKind::Cons))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_run_split_preserves_boundaries_and_declines_sparse_blocks() {
        let body = "aa  é\tb\n".repeat(8192);
        for suffix in ["", "tail", "last  \t"] {
            let base: Arc<str> = Arc::from(format!(" \t{body}{suffix}"));
            let split = pattern_split(&base, r"\s+", 0).unwrap();
            let sp = crate::lazy::as_splitvec(&split).unwrap();
            let expected = pattern_ranges(&base, r"\s+", 0).unwrap();
            assert_eq!(sp.len(), expected.len());
            for (i, (start, end)) in expected.into_iter().enumerate() {
                assert_eq!(sp.piece_str(i), Some(&base[start..end]));
            }
            assert_eq!(sp.filter_non_empty().len(), sp.len() - 1);
        }
        for prefix in [" ".repeat(2048), "x".repeat(32)] {
            let base: Arc<str> = Arc::from(format!("{prefix} {body}"));
            assert!(short_run_split(&base, r"\s+").is_none());
            let split = pattern_split(&base, r"\s+", 0).unwrap();
            let sp = crate::lazy::as_splitvec(&split).unwrap();
            assert_eq!(sp.piece_str(0), Some(prefix.trim()));
            assert_eq!(sp.piece_str(1), Some("aa"));
        }
        let only: Arc<str> = Arc::from(" ".repeat(65536));
        assert!(short_run_split(&only, r"\s+").is_none());
        assert!(short_run_split(&only, r"\|").is_none());
    }

    /// The range-vector fallback (only reachable past 4GB in
    /// production) yields the same pieces as the span path.
    #[test]
    fn split_range_fallback_matches_spans() {
        let base: Arc<str> = Arc::from("a,b,,c,");
        let shown = |limit: i32, use_spans: bool| {
            clj_value::print_to_string(&split_pieces(&base, ",", limit, use_spans).expect("split"))
        };
        assert_eq!(shown(0, false), "[a b  c]");
        assert_eq!(shown(0, true), shown(0, false));
        assert_eq!(shown(-1, true), shown(-1, false));
        assert_eq!(shown(2, true), shown(2, false));
        let large: Arc<str> = Arc::from("x,".repeat(SPLIT_LAZY_MIN + 4));
        assert!(matches!(
            split_pieces(&large, ",", 0, true).expect("large split"),
            Value::Extension(_)
        ));
        let few_big: Arc<str> = Arc::from(format!("{},{}", "a".repeat(2500), "b".repeat(2500)));
        assert!(matches!(
            split_pieces(&few_big, ",", 0, true).expect("few big split"),
            Value::Extension(_)
        ));
        let mut big_spans: Vec<(u32, u32)> = Vec::with_capacity(32 * 1024);
        for i in 0..(32 * 1024) {
            big_spans.push((i as u32, 1));
        }
        big_spans.push_piece(0, 1);
        assert_eq!(big_spans.len(), 32 * 1024 + 1);
        assert!(split_pieces(&base, "(", 0, true).is_err());
    }

    #[test]
    fn ascii_classes_follow_the_jdk_defaults() {
        let cases = [
            (r"a+", r"a+"),
            (r"^-?\d+(\.\d+)?$", r"^-?[[:digit:]]+(\.[[:digit:]]+)?$"),
            (
                r"\D\w\W\s\S",
                r"[[:^digit:]][[:word:]][[:^word:]][[:space:]][[:^space:]]",
            ),
            (r"\b\B", r"(?-u:\b)(?-u:\B)"),
            (
                r"[\d\D\w\W\s\S\b]",
                r"[[:digit:][:^digit:][:word:][:^word:][:space:][:^space:]\b]",
            ),
            (r"[^]\d]\d", r"[^][:digit:]][[:digit:]]"),
            (r"[]\s][a[\w]]\s", r"[][:space:]][a[[:word:]]][[:space:]]"),
            (r"\p{L}\.\\", r"\p{L}\.\\"),
            ("a\\", "a\\"),
        ];
        for (src, want) in cases {
            assert_eq!(ascii_classes(src), want, "{src}");
        }
        // ASCII only, like the JDK: Arabic-Indic digits are not `\d`,
        // a no-break space is not `\s`, `é` is not `\w`.
        let re = compile_source(r"^\d+$").expect("compiles");
        assert!(re.is_match("0123456789") && !re.is_match("\u{663}"));
        assert!(!compile_source(r"\s").expect("compiles").is_match("\u{a0}"));
        assert!(!compile_source(r"\w").expect("compiles").is_match("\u{e9}"));
        assert!(
            compile_source(r"\bab\b")
                .expect("compiles")
                .is_match("x ab y")
        );
        assert!(compile_source("a\\").is_err());
    }

    #[test]
    fn cut_kind_matches_all_whitespace_char_classes() {
        assert!(matches!(
            cut_kind(r"[ \t\n\r\f\x0B]+"),
            Some(CutKind::Run(_))
        ));
        assert!(matches!(cut_kind(r"[ \t\n\r\f]+"), Some(CutKind::Run(_))));
        assert!(matches!(cut_kind(r"[ \t\n\r]+"), Some(CutKind::Run(_))));
        assert!(matches!(cut_kind(r"[\x00-\x20]+"), Some(CutKind::Run(_))));
    }
}
