// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! S5D IO: `*out*`-bindable writers, the `print` family, `newline`,
//! `flush`, `slurp`/`spit`, and `read-string`.
//!
//! Printing honors the bound `*out*` writer (stdout, stderr, or an
//! in-memory buffer); file natives only speak UTF-8 paths.

use std::cell::Cell;
use std::io::Write;
use std::sync::{Arc, Mutex};

use clj_reader::{EvalReadError, ReadCond, Reader, ReaderError, ReaderOpts};
use clj_value::{ExtensionValue, ThrowClass, Value};

use crate::core::{cce_err, cce_message};
use crate::error::{NativeError, jvm_class_of};
use crate::eval::Evaluator;
use crate::lazy::realize_deep;
use crate::ns::{
    NativeFnPtr, check_arity, deref_core, signal_to_native, str_of, throw_class_for,
    throwable_to_native,
};

/// A `*out*`-bindable writer: process stdout/stderr or an
/// in-memory buffer. Identity is the sequence `id`.
#[derive(Debug)]
pub(crate) struct Writer {
    id: u64,
    kind: WriterKind,
}

/// The writer target. Staged for `*out*`/`*err*`/`print`
/// (S5D).
#[derive(Debug)]
#[allow(dead_code)]
enum WriterKind {
    Stdout,
    Stderr,
    Buffer(Arc<Mutex<String>>),
    PrintWriterOn {
        state: Arc<Mutex<PrintWriterState>>,
        // Boxed: two inline `Value`s trip `large_enum_variant`.
        flush_fn: Box<Value>,
        close_fn: Box<Value>,
    },
    FileText {
        state: Arc<Mutex<FileWriterState>>,
    },
}

/// The mutable state of a `PrintWriter-on`: the pending buffer and
/// the closed flag (one lock so the write/close check-and-set is
/// atomic). `autoflush` is stored but never consulted (S16 §1.14:
/// Clojure-level printing never triggers it on the JVM either).
#[derive(Debug)]
struct PrintWriterState {
    buffer: String,
    closed: bool,
    #[allow(dead_code)]
    autoflush: bool,
}

/// A file-backed writer: the open handle, its output charset,
/// the closed flag, and the bare-form BOM latch (one lock so the
/// write/close check-and-set is atomic). Gap-120 slice 3:
/// `clojure.java.io` `writer` results — printable through `*out*`,
/// closable and flushable through the existing writer gates.
#[derive(Debug)]
struct FileWriterState {
    file: std::fs::File,
    charset: crate::ctor::Charset,
    closed: bool,
    bom_written: bool,
}

/// A closed file writer/stream/reader reports the JDK text.
/// Shared with the `clojure.java.io` facsimile and the stream
/// reader close checks (gap-120 slice 3).
pub(crate) fn stream_closed() -> NativeError {
    NativeError::new(ThrowClass::IOException, "Stream closed".to_owned())
}

impl Writer {
    /// The JVM class name for a writer kind.
    fn class_of(kind: &WriterKind) -> &'static str {
        match kind {
            WriterKind::Stdout => "java.io.OutputStreamWriter",
            WriterKind::Stderr => "java.io.PrintWriter",
            WriterKind::Buffer(_) => "java.io.StringWriter",
            WriterKind::PrintWriterOn { .. } => "java.io.PrintWriter",
            WriterKind::FileText { .. } => "java.io.BufferedWriter",
        }
    }
}

impl ExtensionValue for Writer {
    fn class_name(&self) -> String {
        Self::class_of(&self.kind).to_owned()
    }

    fn print(&self) -> String {
        let class = Self::class_of(&self.kind);
        format!("#object[{class} 0x{:x} \"{class}@{:x}\"]", self.id, self.id)
    }

    /// `str` renders a `StringWriter`'s buffer (the JVM
    /// `toString`); every other writer keeps the identity print
    /// (like the JDK, which overrides `toString` only there).
    fn print_str(&self) -> Option<String> {
        match &self.kind {
            WriterKind::Buffer(buf) => buf.lock().ok().map(|s| s.clone()),
            _ => None,
        }
    }

    fn dyn_eq(&self, other: &dyn ExtensionValue) -> bool {
        other
            .as_any()
            .downcast_ref::<Writer>()
            .is_some_and(|o| o.id == self.id)
    }

    fn dyn_hash(&self, state: &mut dyn std::hash::Hasher) {
        state.write_u64(self.id);
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Downcast a value to a writer, if it is one. Shared with the
/// `clojure.java.io` facsimile (writer passthrough).
pub(crate) fn as_writer(v: &Value) -> Option<&Writer> {
    match v {
        Value::Extension(e) => e.as_any().downcast_ref::<Writer>(),
        _ => None,
    }
}

/// A fresh stdout writer value. Staged for `*out*` (S5D).
#[allow(dead_code)]
pub(crate) fn stdout_writer(eval: &mut Evaluator) -> Value {
    Value::Extension(Arc::new(Writer {
        id: eval.next_id(),
        kind: WriterKind::Stdout,
    }))
}

/// A fresh stderr writer value. Staged for `*err*` (S5D).
#[allow(dead_code)]
pub(crate) fn stderr_writer(eval: &mut Evaluator) -> Value {
    Value::Extension(Arc::new(Writer {
        id: eval.next_id(),
        kind: WriterKind::Stderr,
    }))
}

/// A fresh file-backed writer value over an open handle.
/// Gap-120 slice 3: `clojure.java.io` `writer` results.
pub(crate) fn file_writer(
    eval: &mut Evaluator,
    file: std::fs::File,
    charset: crate::ctor::Charset,
) -> Value {
    Value::Extension(Arc::new(Writer {
        id: eval.next_id(),
        kind: WriterKind::FileText {
            state: Arc::new(Mutex::new(FileWriterState {
                file,
                charset,
                closed: false,
                bom_written: false,
            })),
        },
    }))
}

/// A fresh in-memory string writer value. Staged for
/// `with-out-str` (S5D).
#[allow(dead_code)]
pub(crate) fn string_writer(eval: &mut Evaluator) -> Value {
    Value::Extension(Arc::new(Writer {
        id: eval.next_id(),
        kind: WriterKind::Buffer(Arc::new(Mutex::new(String::new()))),
    }))
}

/// The accumulated contents of a string writer (`None` for any
/// other value). Staged for `with-out-str` (S5D).
#[allow(dead_code)]
pub(crate) fn writer_contents(v: &Value) -> Option<String> {
    let w = as_writer(v)?;
    match &w.kind {
        WriterKind::Buffer(buf) => buf.lock().ok().map(|s| s.clone()),
        _ => None,
    }
}

/// An IO failure as an `IOException` carrying the OS message.
/// Shared with the `clojure.java.io` facsimile (stream flush).
pub(crate) fn io_err(e: std::io::Error) -> NativeError {
    NativeError::new(ThrowClass::IOException, e.to_string())
}

/// Write a string to the bound `*out*` writer.
pub(crate) fn write_out(eval: &mut Evaluator, s: &str) -> Result<(), NativeError> {
    let out = deref_core(eval, "*out*");
    write_to_writer(&out, s)
}

/// Write a string to a writer value (nil → the `write` NPE,
/// non-writer → the `Writer` CCE — shared by `write_out`,
/// `print-simple`, `print-ctor`, and the print driver).
pub(crate) fn write_to_writer(w: &Value, s: &str) -> Result<(), NativeError> {
    if matches!(w, Value::Nil) {
        return Err(NativeError::new(
            ThrowClass::NullPointerException,
            "Cannot invoke \"java.io.Writer.write(String)\" because \"w\" is null".to_owned(),
        ));
    }
    let Some(w) = as_writer(w) else {
        return Err(NativeError::new(
            ThrowClass::ClassCastException,
            cce_message(&jvm_class_of(w), "java.io.Writer"),
        ));
    };
    match &w.kind {
        WriterKind::Stdout => std::io::stdout()
            .lock()
            .write_all(s.as_bytes())
            .map_err(io_err),
        WriterKind::Stderr => std::io::stderr()
            .lock()
            .write_all(s.as_bytes())
            .map_err(io_err),
        WriterKind::Buffer(buf) => {
            buf.lock().unwrap_or_else(|e| e.into_inner()).push_str(s);
            Ok(())
        }
        // Writes to a closed `PrintWriter-on` drop (like the JVM).
        WriterKind::PrintWriterOn { state, .. } => {
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.closed {
                st.buffer.push_str(s);
            }
            Ok(())
        }
        WriterKind::FileText { state } => write_file_text(state, s),
    }
}

/// One write to a file-backed writer: closed reports the JDK
/// text, otherwise the charset-encoded bytes append — with the
/// bare-form BOM ahead of the first non-empty write only (empty
/// writes emit nothing and don't latch, like the JDK
/// `OutputStreamWriter`, which defers the BOM the same way).
fn write_file_text(state: &Arc<Mutex<FileWriterState>>, s: &str) -> Result<(), NativeError> {
    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    if st.closed {
        return Err(stream_closed());
    }
    let bom = !st.bom_written && !s.is_empty();
    st.bom_written |= !s.is_empty();
    let bytes = crate::ctor::encode(st.charset, s, bom);
    st.file.write_all(&bytes).map_err(io_err)
}

/// A writer value's validity without writing (nil → the `write`
/// NPE, non-writer → the `Writer` CCE — the upfront `*out*`
/// validation and the `print-simple`/`print-ctor` writer checks).
pub(crate) fn check_writer(w: &Value) -> Result<(), NativeError> {
    if matches!(w, Value::Nil) {
        return Err(NativeError::new(
            ThrowClass::NullPointerException,
            "Cannot invoke \"java.io.Writer.write(String)\" because \"w\" is null".to_owned(),
        ));
    }
    if as_writer(w).is_none() {
        return Err(NativeError::new(
            ThrowClass::ClassCastException,
            cce_message(&jvm_class_of(w), "java.io.Writer"),
        ));
    }
    Ok(())
}

/// Flush `*out*` (stdout flushes, `PrintWriter-on` delivers its
/// buffer, anything else is a no-op) and count the flush for the
/// `*flush-on-newline*` test hook.
pub(crate) fn flush_out(eval: &mut Evaluator) -> Result<(), NativeError> {
    eval.bump_flush_count();
    let out = deref_core(eval, "*out*");
    if let Some(w) = as_writer(&out) {
        match &w.kind {
            WriterKind::Stdout => {
                std::io::stdout().lock().flush().map_err(io_err)?;
            }
            WriterKind::PrintWriterOn { .. } | WriterKind::FileText { .. } => {
                flush_writer(eval, w)?;
            }
            WriterKind::Stderr | WriterKind::Buffer(_) => {}
        }
    }
    Ok(())
}

/// Flush a writer: `PrintWriter-on` delivers its buffer,
/// file-backed writers flush the handle (closed reports the JDK
/// text), anything else is a no-op.
fn flush_writer(eval: &mut Evaluator, w: &Writer) -> Result<(), NativeError> {
    match &w.kind {
        WriterKind::PrintWriterOn {
            state, flush_fn, ..
        } => flush_print_writer(eval, state, flush_fn),
        WriterKind::FileText { state } => flush_file_writer(state),
        WriterKind::Stdout | WriterKind::Stderr | WriterKind::Buffer(_) => Ok(()),
    }
}

/// Deliver a `PrintWriter-on` buffer to its flush fn (skipped when
/// empty — the buffer takes under the lock, the user fn runs after,
/// so re-entrant writes land fresh).
fn flush_print_writer(
    eval: &mut Evaluator,
    state: &Arc<Mutex<PrintWriterState>>,
    flush_fn: &Value,
) -> Result<(), NativeError> {
    let taken = {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut st.buffer)
    };
    if taken.is_empty() {
        return Ok(());
    }
    eval.call(flush_fn, &[Value::Str(Arc::from(taken.as_str()))])
        .map(|_| ())
        .map_err(signal_to_native)
}

/// Flush a file-backed writer (closed reports the JDK text).
fn flush_file_writer(state: &Arc<Mutex<FileWriterState>>) -> Result<(), NativeError> {
    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    if st.closed {
        return Err(stream_closed());
    }
    st.file.flush().map_err(io_err)
}

/// Close a writer: `PrintWriter-on` flushes then runs its close
/// fn, file-backed writers flush and latch (second closes no-op),
/// anything else is a no-op.
fn close_writer(eval: &mut Evaluator, w: &Writer) -> Result<(), NativeError> {
    match &w.kind {
        WriterKind::PrintWriterOn {
            state,
            flush_fn,
            close_fn,
        } => close_print_writer(eval, state, flush_fn, close_fn),
        WriterKind::FileText { state } => close_file_writer(state),
        WriterKind::Stdout | WriterKind::Stderr | WriterKind::Buffer(_) => Ok(()),
    }
}

/// Close a `PrintWriter-on`: flush first, then the close fn unless
/// nil; second closes no-op.
fn close_print_writer(
    eval: &mut Evaluator,
    state: &Arc<Mutex<PrintWriterState>>,
    flush_fn: &Value,
    close_fn: &Value,
) -> Result<(), NativeError> {
    let taken = {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return Ok(());
        }
        st.closed = true;
        std::mem::take(&mut st.buffer)
    };
    if !taken.is_empty() {
        eval.call(flush_fn, &[Value::Str(Arc::from(taken.as_str()))])
            .map(|_| ())
            .map_err(signal_to_native)?;
    }
    if !matches!(close_fn, Value::Nil) {
        eval.call(close_fn, &[])
            .map(|_| ())
            .map_err(signal_to_native)?;
    }
    Ok(())
}

/// Close a file-backed writer: flush and latch (second closes
/// no-op, like the JVM).
fn close_file_writer(state: &Arc<Mutex<FileWriterState>>) -> Result<(), NativeError> {
    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    if st.closed {
        return Ok(());
    }
    st.closed = true;
    // A never-written bare-form writer still emits its BOM (the JDK
    // end-of-input flush); fixed-endianness forms emit nothing.
    if !st.bom_written {
        st.bom_written = true;
        let cs = st.charset;
        st.file
            .write_all(crate::ctor::bom_bytes(cs))
            .map_err(io_err)?;
    }
    st.file.flush().map_err(io_err)
}

/// `close` on a writer value (`None` for non-writers — the miss
/// shapes; void, so never a bean key).
pub(crate) fn close_writer_value(
    eval: &mut Evaluator,
    e: &Arc<dyn ExtensionValue>,
) -> Option<Result<Value, NativeError>> {
    let w = e.as_any().downcast_ref::<Writer>()?;
    Some(close_writer(eval, w).map(|()| Value::Nil))
}

/// `flush` on a writer value (`None` for non-writers — the miss
/// shapes; void, so never a bean key).
pub(crate) fn flush_writer_value(
    eval: &mut Evaluator,
    e: &Arc<dyn ExtensionValue>,
) -> Option<Result<Value, NativeError>> {
    let w = e.as_any().downcast_ref::<Writer>()?;
    Some(flush_writer(eval, w).map(|()| Value::Nil))
}

/// Serializes whole-print emissions across threads. Pre-S8
/// `print_impl` rendered the full line and issued one write (one
/// lock acquisition — atomic); the per-arg `pr-on` driver issues
/// several writes, so racing `println`s interleave mid-line without
/// this (`T5-LINE-0T0-LINE-0`, msrv `run_joins_drainers_at_exit`).
/// Re-entry safe: nested prints on the same thread (a user
/// `print-method` re-entering `print`, pinned to overflow like the
/// JVM) skip the mutex and emit inline, while other threads block.
static PRINT_EMISSION_LOCK: Mutex<()> = Mutex::new(());
thread_local! {
    static PRINT_EMISSION_DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// Held across one top-level print emission (`print_impl`,
/// `newline`, `print-simple`, `print-ctor`). Depth-tracked so the
/// same thread never deadlocks on re-entry; the mutex is only ever
/// uncontended-then-held (no lock ordering: emission never waits on
/// another thread while holding it).
pub(crate) struct EmissionGuard {
    _lock: Option<std::sync::MutexGuard<'static, ()>>,
}

impl EmissionGuard {
    pub(crate) fn acquire() -> Self {
        let nested = PRINT_EMISSION_DEPTH.with(|d| {
            let n = d.get();
            d.set(n + 1);
            n
        });
        let lock = if nested == 0 {
            Some(clj_value::unpoison(PRINT_EMISSION_LOCK.lock()))
        } else {
            None
        };
        Self { _lock: lock }
    }
}

impl Drop for EmissionGuard {
    fn drop(&mut self) {
        PRINT_EMISSION_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// `print`/`println`/`pr`/`prn`: space-joined (no trailing space);
/// `ln` appends a newline. `readably` overrides the binding when
/// given (`print` binds false, `pr` honors). Every arg renders
/// through the `pr-on` driver (user `print-method`/`print-dup`
/// entries fire); `*out*` re-reads per arg, and the `ln` newline
/// flushes iff `*flush-on-newline*` is truthy. The whole emission
/// holds the emission lock (atomic lines across threads).
fn print_impl(
    eval: &mut Evaluator,
    args: &[Value],
    readably: Option<bool>,
    ln: bool,
) -> Result<Value, NativeError> {
    // Eager validation first (limits CCE before anything realizes
    // or writes, as before).
    let snap = eval.print_snap_mut()?;
    let mut opts = snap.opts.clone();
    if let Some(r) = readably {
        opts.readably = r;
    }
    if print_scalars(eval, args, &opts, &snap, ln)? {
        return Ok(Value::Nil);
    }
    let mut vals = Vec::with_capacity(args.len());
    for arg in args {
        vals.push(realize_deep(eval, arg).map_err(signal_to_native)?);
    }
    // The `readably` override binds like the JVM's `print` (the
    // driver defaults read the binding back).
    let depth = crate::printsys::maybe_bind_print_readably(eval, readably);
    // Upfront `*out*` validation (stock NPE/CCE) whenever output
    // follows; bare `pr`/`print` write nothing (not even a check).
    if !vals.is_empty() || ln {
        let out = deref_core(eval, "*out*");
        if let Err(e) = check_writer(&out) {
            eval.pop_bindings(depth);
            return Err(e);
        }
    }
    // One emission, one lock-hold: the arg writes, the `ln`
    // newline, and its flush serialize against other threads'
    // emissions (pre-S8 single-write atomicity).
    let _emission = EmissionGuard::acquire();
    let result = print_args(eval, &vals, ln);
    eval.pop_bindings(depth);
    result?;
    if ln && deref_core(eval, "*flush-on-newline*").is_truthy() {
        flush_out(eval)?;
    }
    Ok(Value::Nil)
}

/// `print`/`println`/`pr`/`prn` of scalars under the booted print
/// methods (#271): every arg is nil, a boolean, long, double, string,
/// char or keyword, which `print-method` renders through
/// `scalar_default` as `pr_to_string` under the ambient options (no meta
/// to prefix, `*print-dup*` off). The line builds once and goes out in
/// one write, with no `*print-readably*` frame (`opts` carries the
/// override) and no per-arg dispatch; the `*out*` check, the emission
/// lock and the flush stay. `false` leaves the call to the general road
/// (other args, live print methods, `*print-dup*`, no args).
fn write_plain_str(out: &Value, s: &str, ln: bool) -> Result<(), NativeError> {
    let _emission = EmissionGuard::acquire();
    if matches!(
        as_writer(out),
        Some(Writer {
            kind: WriterKind::Stdout,
            ..
        })
    ) {
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(s.as_bytes()).map_err(io_err)?;
        if ln {
            stdout.write_all(b"\n").map_err(io_err)?;
        }
        return Ok(());
    }
    write_to_writer(out, s)?;
    if ln {
        write_to_writer(out, "\n")?;
    }
    Ok(())
}

fn print_scalars(
    eval: &mut Evaluator,
    args: &[Value],
    opts: &clj_value::PrintOpts,
    snap: &crate::eval::PrintSnap,
    ln: bool,
) -> Result<bool, NativeError> {
    let plain = !args.is_empty() && args.iter().all(is_print_scalar);
    if !plain || !snap.defaults_only || snap.dup {
        return Ok(false);
    }
    check_writer(&snap.out)?;
    match (opts.readably, args) {
        (false, [Value::Str(s)]) => write_plain_str(&snap.out, s, ln)?,
        _ => {
            let line = scalar_line(args, opts, ln);
            let _emission = EmissionGuard::acquire();
            write_to_writer(&snap.out, &line)?;
        }
    }
    if ln && snap.flush {
        flush_out(eval)?;
    }
    Ok(true)
}

const STREAM_CHUNK_BYTES: usize = 16 * 1024;

fn is_join_plain(v: &Value) -> bool {
    matches!(
        v,
        Value::Str(_)
            | Value::Int(_)
            | Value::Char(_)
            | Value::Bool(_)
            | Value::Double(_)
            | Value::Float(_)
            | Value::Nil
    )
}

fn flush_stream_buf(out: &Value, buf: &mut String) -> Result<(), NativeError> {
    if !buf.is_empty() {
        write_to_writer(out, buf)?;
        buf.clear();
    }
    Ok(())
}

fn emit_stream_str(out: &Value, buf: &mut String, s: &str) -> Result<(), NativeError> {
    if s.len() >= STREAM_CHUNK_BYTES {
        flush_stream_buf(out, buf)?;
        return write_to_writer(out, s);
    }
    buf.push_str(s);
    if buf.len() >= STREAM_CHUNK_BYTES {
        flush_stream_buf(out, buf)?;
    }
    Ok(())
}

fn emit_stream_plain(
    eval: &mut Evaluator,
    out: &Value,
    buf: &mut String,
    v: &Value,
) -> Result<(), NativeError> {
    if let Value::Str(s) = v {
        return emit_stream_str(out, buf, s);
    }
    crate::core::str_push(buf, eval, v)?;
    if buf.len() >= STREAM_CHUNK_BYTES {
        flush_stream_buf(out, buf)?;
    }
    Ok(())
}

enum StreamJoin<'a> {
    Packed(&'a clj_value::PackedStrings),
    Ints(&'a [i64]),
    Doubles(&'a [f64]),
    Vals(&'a [Value]),
    Split(&'a clj_value::SplitVecValue),
}

fn classify_stream_join(coll: &Value) -> Option<StreamJoin<'_>> {
    if let Value::Vector(v) = coll {
        if let Some(ps) = v.as_packed_strs() {
            return Some(StreamJoin::Packed(ps));
        }
        if let Some(ints) = v.as_flat_ints() {
            return Some(StreamJoin::Ints(ints));
        }
        if let Some(dbls) = v.as_flat_doubles() {
            return Some(StreamJoin::Doubles(dbls));
        }
        if let Some(xs) = v.as_flat_values() {
            if xs.iter().all(is_join_plain) {
                return Some(StreamJoin::Vals(xs));
            }
        }
        return None;
    }
    crate::lazy::as_splitvec(coll).map(StreamJoin::Split)
}

fn stream_packed_strs(
    out: &Value,
    buf: &mut String,
    sep: &str,
    ps: &clj_value::PackedStrings,
) -> Result<(), NativeError> {
    for i in 0..ps.len() {
        if i > 0 {
            emit_stream_str(out, buf, sep)?;
        }
        emit_stream_str(out, buf, ps.get_str(i).unwrap_or(""))?;
    }
    Ok(())
}

fn stream_flat_ints(
    out: &Value,
    buf: &mut String,
    sep: &str,
    ints: &[i64],
) -> Result<(), NativeError> {
    for (i, &n) in ints.iter().enumerate() {
        if i > 0 {
            emit_stream_str(out, buf, sep)?;
        }
        crate::core::push_long(buf, n);
        if buf.len() >= STREAM_CHUNK_BYTES {
            flush_stream_buf(out, buf)?;
        }
    }
    Ok(())
}

fn stream_flat_values(
    eval: &mut Evaluator,
    out: &Value,
    buf: &mut String,
    sep: &str,
    xs: &[Value],
) -> Result<(), NativeError> {
    for (i, item) in xs.iter().enumerate() {
        if i > 0 {
            emit_stream_str(out, buf, sep)?;
        }
        emit_stream_plain(eval, out, buf, item)?;
    }
    Ok(())
}

fn stream_split_vec(
    out: &Value,
    buf: &mut String,
    sep: &str,
    sp: &clj_value::SplitVecValue,
) -> Result<(), NativeError> {
    for i in 0..sp.len() {
        if i > 0 {
            emit_stream_str(out, buf, sep)?;
        }
        emit_stream_str(out, buf, sp.piece_str(i).unwrap_or(""))?;
    }
    Ok(())
}

fn stream_flat_doubles(
    eval: &mut Evaluator,
    out: &Value,
    buf: &mut String,
    sep: &str,
    dbls: &[f64],
) -> Result<(), NativeError> {
    for (i, &d) in dbls.iter().enumerate() {
        if i > 0 {
            emit_stream_str(out, buf, sep)?;
        }
        crate::core::str_push(buf, eval, &Value::Double(d))?;
        if buf.len() >= STREAM_CHUNK_BYTES {
            flush_stream_buf(out, buf)?;
        }
    }
    Ok(())
}

fn stream_join_kind(
    eval: &mut Evaluator,
    out: &Value,
    buf: &mut String,
    sep: &str,
    kind: StreamJoin<'_>,
) -> Result<(), NativeError> {
    match kind {
        StreamJoin::Packed(ps) => stream_packed_strs(out, buf, sep, ps),
        StreamJoin::Ints(ints) => stream_flat_ints(out, buf, sep, ints),
        StreamJoin::Doubles(dbls) => stream_flat_doubles(eval, out, buf, sep, dbls),
        StreamJoin::Vals(xs) => stream_flat_values(eval, out, buf, sep, xs),
        StreamJoin::Split(sp) => stream_split_vec(out, buf, sep, sp),
    }
}

/// Stream `(println|print (clojure.string/join sep coll))` directly to `*out*`
/// without allocating a full joined `String` / `Arc<str>` (#271).
/// `flags`: bit 0 = append `\n`, bit 1 = flush when `*flush-on-newline*` is set.
/// Returns `Ok(false)` without writing anything when a general fallback is needed.
pub(crate) fn try_print_join(
    eval: &mut Evaluator,
    sep: &Value,
    coll: &Value,
    flags: u8,
) -> Result<bool, NativeError> {
    let Some(sep_str) = crate::stdlib_natives::fast_join_sep(sep) else {
        return Ok(false);
    };
    let Some(kind) = classify_stream_join(coll) else {
        return Ok(false);
    };
    let snap = eval.print_snap_mut()?;
    if !snap.defaults_only || snap.dup {
        return Ok(false);
    }
    check_writer(&snap.out)?;
    let mut buf = String::new();
    {
        let _emission = EmissionGuard::acquire();
        stream_join_kind(eval, &snap.out, &mut buf, &sep_str, kind)?;
        if (flags & 1) != 0 {
            buf.push('\n');
        }
        flush_stream_buf(&snap.out, &mut buf)?;
    }
    if (flags & 2) != 0 && snap.flush {
        flush_out(eval)?;
    }
    Ok(true)
}

/// The line [`print_scalars`] writes: each arg rendered by `pr_into`,
/// spaced, plus the `ln` newline, in one buffer presized for the
/// strings (no regrowth copying a big one).
fn scalar_line(args: &[Value], opts: &clj_value::PrintOpts, ln: bool) -> String {
    let cap = (args.iter())
        .map(|v| match v {
            Value::Str(s) => s.len() + 2,
            _ => 24,
        })
        .sum::<usize>();
    let mut line = String::with_capacity(cap + args.len() + 1);
    for (i, v) in args.iter().enumerate() {
        if i > 0 {
            line.push(' ');
        }
        clj_value::pr_into(v, opts, &mut line);
    }
    if ln {
        line.push('\n');
    }
    line
}

/// The values [`print_scalars`] renders directly (none carries meta).
pub(crate) fn is_print_scalar(v: &Value) -> bool {
    matches!(
        v,
        Value::Nil
            | Value::Bool(_)
            | Value::Int(_)
            | Value::Double(_)
            | Value::Float(_)
            | Value::Str(_)
            | Value::Char(_)
            | Value::Keyword(_)
    )
}

/// One `pr-on` per arg (separators between, `*out*` re-read per
/// arg) plus the `ln` newline on the current `*out*`.
fn print_args(eval: &mut Evaluator, vals: &[Value], ln: bool) -> Result<(), NativeError> {
    for (i, v) in vals.iter().enumerate() {
        let out = deref_core(eval, "*out*");
        check_writer(&out)?;
        if i > 0 {
            write_to_writer(&out, " ")?;
        }
        crate::printsys::pr_on(eval, v, &out).map_err(signal_to_native)?;
    }
    if ln {
        let out = deref_core(eval, "*out*");
        write_to_writer(&out, "\n")?;
    }
    Ok(())
}

fn native_print(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    print_impl(eval, args, Some(false), false)
}

fn native_println(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    print_impl(eval, args, Some(false), true)
}

fn native_pr(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    print_impl(eval, args, None, false)
}

fn native_prn(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    print_impl(eval, args, None, true)
}

/// Print one prebuilt line (`print`, human-readable, no newline).
pub(crate) fn print_str(eval: &mut Evaluator, line: &str) -> Result<(), NativeError> {
    print_value(eval, &Value::Str(Arc::from(line)))
}

/// `(print v)`: one value, as `print` renders it.
pub(crate) fn print_value(eval: &mut Evaluator, v: &Value) -> Result<(), NativeError> {
    print_impl(eval, std::slice::from_ref(v), Some(false), false)?;
    Ok(())
}

/// `time`: `prn` one prebuilt line (readable + newline, like the
/// JVM `(prn (str ...))`).
pub(crate) fn prn_str(eval: &mut Evaluator, line: &str) -> Result<(), NativeError> {
    print_impl(
        eval,
        std::slice::from_ref(&Value::Str(Arc::from(line))),
        None,
        true,
    )?;
    Ok(())
}

/// `newline`: writes `\n` to `*out*`. Serialized with print
/// emissions so it cannot land mid-`println` (pre-S8 both were
/// single writes through the same lock).
fn native_newline(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/newline", args, &[0])?;
    let _emission = EmissionGuard::acquire();
    write_out(eval, "\n")?;
    Ok(Value::Nil)
}

/// `flush`: flushes stdout when `*out*` is stdout, else a no-op.
fn native_flush(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/flush", args, &[0])?;
    flush_out(eval)?;
    Ok(Value::Nil)
}

/// The `:encoding` check: only UTF-8 (any case) is supported.
fn check_encoding(v: &Value) -> Result<(), NativeError> {
    match v {
        Value::Str(s) if s.eq_ignore_ascii_case("utf-8") => Ok(()),
        _ => Err(NativeError::new(
            ThrowClass::UnsupportedOperationException,
            format!("unsupported encoding: {}", str_of(v)),
        )),
    }
}

/// File option pairs: odd counts name the last item, `:encoding`
/// must be UTF-8, unknown keys are ignored. Returns whether
/// `:append` is truthy (`:append` itself is ignored unless wanted).
fn file_opts(opts: &[Value], want_append: bool) -> Result<bool, NativeError> {
    if opts.len() % 2 == 1 {
        let last = &opts[opts.len() - 1];
        return Err(NativeError::new(
            ThrowClass::IllegalArgumentException,
            format!("No value supplied for key: {}", str_of(last)),
        ));
    }
    let mut append = false;
    // (`chunks_exact`, not `as_chunks`: the latter is 1.88+,
    // past the 1.85 MSRV floor.)
    for pair in opts.chunks_exact(2) {
        let name = match &pair[0] {
            Value::Keyword(kw) if kw.namespace().is_none() => kw.name(),
            _ => continue,
        };
        match name {
            "encoding" => check_encoding(&pair[1])?,
            "append" if want_append => append = pair[1].is_truthy(),
            _ => {}
        }
    }
    Ok(append)
}

/// The OS message with any ` (os error N)` suffix stripped.
fn strerror(e: &std::io::Error) -> String {
    let s = e.to_string();
    match s.rfind(" (os error ") {
        Some(i) if s.ends_with(')') => s[..i].to_owned(),
        _ => s,
    }
}

/// A file failure: missing files name the path plus the bare OS
/// message, anything else is the bare display. Shared with the
/// `clojure.java.io` facsimile (gap-120 slice 3).
pub(crate) fn file_err(path: &str, e: std::io::Error) -> NativeError {
    if e.kind() == std::io::ErrorKind::NotFound {
        NativeError::new(
            ThrowClass::FileNotFoundException,
            format!("{path} ({})", strerror(&e)),
        )
    } else {
        NativeError::new(ThrowClass::IOException, e.to_string())
    }
}

/// A `slurp`/`spit` path argument (#205): strings directly,
/// `File`s via their path (upstream opens through
/// `clojure.java.io`, which coerces both).
fn open_path_arg(v: &Value) -> Option<String> {
    match v {
        Value::Str(s) => Some(s.to_string()),
        f => crate::jdkio::file_path(f),
    }
}

/// `slurp`: read a file as a UTF-8 string, or drain a reader
/// fully (issue #201 S8: upstream opens `f` with `jio/reader`,
/// which passes readers through — `(slurp *in*)` is the recipes
/// stdin shape).
fn native_slurp(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    if args.is_empty() {
        return Err(NativeError::arity("clojure.core/slurp", 0));
    }
    if let Some(reader) = crate::reader::as_reader(&args[0]) {
        file_opts(&args[1..], false)?;
        let text = crate::reader::slurp_reader(reader)?;
        return Ok(Value::Str(Arc::from(text.as_str())));
    }
    let Some(path) = open_path_arg(&args[0]) else {
        return Err(NativeError::new(
            ThrowClass::IllegalArgumentException,
            format!("Cannot open <{}> as an InputStream.", str_of(&args[0])),
        ));
    };
    file_opts(&args[1..], false)?;
    let path_str: &str = &path;
    let text = std::fs::read_to_string(path_str).map_err(|e| file_err(path_str, e))?;
    Ok(Value::Str(Arc::from(text.as_str())))
}

/// `spit`: write a string to a file (appending with `:append`,
/// creating either way).
fn native_spit(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    if args.len() < 2 {
        return Err(NativeError::arity("clojure.core/spit", args.len()));
    }
    let Some(path) = open_path_arg(&args[0]) else {
        return Err(NativeError::new(
            ThrowClass::IllegalArgumentException,
            format!("Cannot open <{}> as an OutputStream.", str_of(&args[0])),
        ));
    };
    let Value::Str(content) = &args[1] else {
        return Err(cce_err(&args[1], "java.lang.String"));
    };
    let append = file_opts(&args[2..], true)?;
    let path_str: &str = &path;
    let content_str: &str = content;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true);
    if append {
        opts.append(true);
    } else {
        opts.truncate(true);
    }
    (|| -> std::io::Result<()> {
        let mut f = opts.open(path_str)?;
        f.write_all(content_str.as_bytes())
    })()
    .map_err(|e| file_err(path_str, e))?;
    Ok(Value::Nil)
}

/// `read-string`: read one form (no line numbers, like the JVM).
/// S7 gates run after the string checks (probes `g-rs-*`).
/// The 2-arity reuses the `read` opts parser (issue #40: every
/// `rs-opts-*` oracle row agrees with the `r-opts-*`/`r-feat-*`/
/// `r-rc-*` pins), except the string validates FIRST (probes
/// `rs-opts-order`, `rs-opts-order-nil`) and nil fails with the
/// `String.length` NPE (probe `rs-opts-nilstr`), not the 1-arity
/// bare NPE. Errors stay bare `RuntimeException`s (no
/// `ReaderException` wrapper — every `rs-opts-*` throw row).
pub(crate) fn native_read_string(
    eval: &mut Evaluator,
    args: &[Value],
) -> Result<Value, NativeError> {
    check_arity("clojure.core/read-string", args, &[1, 2])?;
    let s_arg = args.last().expect("arity 1..=2 has a last arg");
    if matches!(s_arg, Value::Nil) {
        let message = if args.len() == 2 {
            "Cannot invoke \"String.length()\" because \"s\" is null".to_owned()
        } else {
            String::new()
        };
        return Err(NativeError::new(ThrowClass::NullPointerException, message));
    }
    let Value::Str(s) = s_arg else {
        return Err(cce_err(s_arg, "java.lang.String"));
    };
    let seed = crate::reader::seed_read_gates(eval)?;
    // Syntax-quote and `::` resolve against the synced current
    // namespace (read-time, like the JVM); `line_numbers: false`
    // gives `read-string` behavior (bare EOF errors, no meta).
    let cur = eval.current_ns_name();
    let mut opts = ReaderOpts {
        current_ns: cur.clone(),
        line_numbers: false,
        read_cond: ReadCond::Deny,
        ..Default::default()
    };
    // The 1-arity keeps deny-everything defaults (probe
    // `rs-opts-none`); the 2-arity parses the opts map (the
    // `recursive` tail is `read`-only — there is no wrapper to
    // skip here).
    let (eof_error, eof_value) = if args.len() == 2 {
        let (eof_error, eof_value, _) = crate::reader::parse_read_opts(&args[0], &mut opts)?;
        (eof_error, eof_value)
    } else {
        (true, Value::Nil)
    };
    // Live-or-removed (the detached `*ns*` keeps aliases/refers,
    // like the JVM; #80).
    crate::reader::apply_reader_maps(eval, &cur, &mut opts, false);
    crate::core::snapshot_data_readers(eval, &mut opts)?;
    opts.read_eval = seed.read_eval;
    opts.suppress_read = seed.suppress_read;
    opts.resolver_bound = seed.resolver_bound;
    // `read_form(false)` separates clean EOF (`None` → the `:eof`
    // value, probes `rs-opts-eof*`) from truncated input (`Err` →
    // always throws, probes `rs-opts-eof-trunc*`); `read_str`
    // cannot (both are bare `Eof` without line numbers).
    let text: &str = s;
    let mut reader = Reader::new(text, &opts);
    let outcome = {
        let mut hooks = crate::reader::LiveReadHooks::new(eval);
        reader.read_form(false, &mut hooks)
    };
    let fired = reader.take_fired();
    // Effects precede every outcome (fired tags ran during the read
    // — probe `e-discard-eof` fires before the EOF), so drain first.
    crate::core::drain_fired_tags(eval, fired, opts.suppress_read)?;
    match outcome {
        Ok(Some(v)) => crate::core::resolve_data_readers(eval, v, opts.suppress_read),
        Ok(None) if !eof_error => Ok(eof_value),
        Ok(None) => Err(NativeError::new(
            ThrowClass::RuntimeException,
            "EOF while reading".to_owned(),
        )),
        Err(e) => Err(land_read_string_error(e)),
    }
}

/// A `read-string` failure as a native error: a `#=` or resolver
/// throwable surfaces raw — class, message, data, and cause intact
/// (S7 probes `c-*`, `d-*`, `f-sq-currentnil`); S6 consult errors
/// keep their JVM classes (a broken table is a `ClassCastException`,
/// invalid payloads throw the validator's class); everything else
/// stays the bare `RuntimeException` the JVM reports without line
/// numbers (S7 probes `e-trunc`, `c-eof`, `f-nilalias`).
fn land_read_string_error(e: ReaderError) -> NativeError {
    if let ReaderError::EvalFailed {
        error: EvalReadError::Failed(t),
        ..
    } = &e
    {
        return throwable_to_native(t);
    }
    match e {
        ReaderError::TableCce { .. } | ReaderError::TagInvoke { .. } => {
            NativeError::new(throw_class_for(e.jvm_class()), e.message())
        }
        _ => NativeError::new(ThrowClass::RuntimeException, e.message()),
    }
}

/// The S5D IO natives installed into `clojure.core`.
pub(crate) const IO_LITE_NATIVES: &[(&str, NativeFnPtr)] = &[
    ("print", native_print),
    ("println", native_println),
    ("pr", native_pr),
    ("prn", native_prn),
    ("newline", native_newline),
    ("flush", native_flush),
    ("slurp", native_slurp),
    ("spit", native_spit),
    ("PrintWriter-on", native_printwriter_on),
];

/// `PrintWriter-on`: a callback writer over an in-memory buffer —
/// flush delivers the buffer to `flush-fn`, close flushes then runs
/// `close-fn` (unless nil) exactly once. The autoflush flag is
/// stored, never consulted (nothing auto-flushes on the port); a
/// non-fn flush fn fails at flush time, not here.
fn native_printwriter_on(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/PrintWriter-on", args, &[2, 3])?;
    Ok(Value::Extension(Arc::new(Writer {
        id: eval.next_id(),
        kind: WriterKind::PrintWriterOn {
            state: Arc::new(Mutex::new(PrintWriterState {
                buffer: String::new(),
                closed: false,
                autoflush: args.get(2).is_some_and(Value::is_truthy),
            })),
            flush_fn: Box::new(args[0].clone()),
            close_fn: Box::new(args[1].clone()),
        },
    })))
}

#[cfg(test)]
mod tests {
    use std::io::Error;

    use super::*;

    #[test]
    fn writer_contents_non_buffer_is_none() {
        // Process writers carry no accumulated contents.
        let stdout = Value::Extension(Arc::new(Writer {
            id: 0,
            kind: WriterKind::Stdout,
        }));
        assert_eq!(writer_contents(&stdout), None);
        let stderr = Value::Extension(Arc::new(Writer {
            id: 1,
            kind: WriterKind::Stderr,
        }));
        assert_eq!(writer_contents(&stderr), None);
    }

    #[test]
    fn io_err_carries_os_message() {
        // Any IO failure formats as an IOException (a real failing
        // stdout write is not inducible in-process, so the
        // constructor is covered directly).
        let err = io_err(Error::other("boom"));
        assert_eq!(err.class, ThrowClass::IOException);
        assert_eq!(err.message, "boom");
    }

    #[test]
    fn strerror_keeps_suffixless_messages() {
        // Custom errors carry no ` (os error N)` suffix to strip.
        let custom = Error::other("custom");
        assert_eq!(strerror(&custom), "custom");
    }

    #[test]
    fn spit_onto_directory_fails_with_file_error() {
        let mut eval = Evaluator::new_bare("user");
        let dir = std::env::temp_dir().to_string_lossy().into_owned();
        let err = native_spit(
            &mut eval,
            &[
                Value::Str(Arc::from(dir.as_str())),
                Value::Str(Arc::from("x")),
            ],
        )
        .unwrap_err();
        assert!(
            matches!(
                err.class,
                ThrowClass::FileNotFoundException | ThrowClass::IOException
            ),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn collection_print_restores_readably_after_writer_error() {
        let mut eval = crate::boot();
        let results = eval
            .eval_source(
                "(try (binding [*out* nil] (print []))
                   (catch NullPointerException _ :writer-error))
                 *print-readably*",
            )
            .unwrap();
        assert_eq!(
            results[0],
            Value::Keyword(clj_value::Keyword::new(None, "writer-error"))
        );
        assert_eq!(results[1], Value::Bool(true));
    }

    #[test]
    fn print_plain_str_and_try_print_join_paths() {
        let mut eval = crate::boot();
        // print_scalars single-string fast path (`print`/`println`) vs `pr`/`prn`/multi-arg
        let res = eval
            .eval_source(
                "[(with-out-str (print \"hi\")) \
                  (with-out-str (println \"hi\")) \
                  (with-out-str (pr \"hi\")) \
                  (with-out-str (prn \"hi\")) \
                  (with-out-str (println 1 \"a\"))]",
            )
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(
            crate::native_abi::print_constant(&res),
            "[\"hi\" \"hi\\n\" \"\\\"hi\\\"\" \"\\\"hi\\\"\\n\" \"1 a\\n\"]"
        );

        let run_stream =
            |eval: &mut Evaluator, sep: &Value, coll: &Value, flags: u8| -> (bool, String) {
                let w = Value::Extension(Arc::new(Writer {
                    id: eval.next_id(),
                    kind: WriterKind::Buffer(Arc::new(Mutex::new(String::new()))),
                }));
                let out_id = crate::ns::core_var(eval, "*out*").expect("*out*");
                let depth =
                    eval.push_binding(crate::ns::core_var_handle(out_id, "*out*"), w.clone());
                let hit = try_print_join(eval, sep, coll, flags).unwrap();
                eval.pop_bindings(depth);
                (hit, writer_contents(&w).unwrap_or_default())
            };

        let comma = Value::Str(Arc::from(","));

        // PackedStrings: small items, chunk-flush >= 16 KiB, and single piece >= 16 KiB
        let mut ps = clj_value::PackedStrings::new();
        assert!(ps.try_push("head"));
        let big = "X".repeat(STREAM_CHUNK_BYTES);
        assert!(ps.try_push(&big));
        let med = "m".repeat(5000);
        for _ in 0..4 {
            assert!(ps.try_push(&med));
        }
        let ps_val = Value::Vector(clj_value::Vector::from_packed_strs(ps));
        let (hit, out) = run_stream(&mut eval, &comma, &ps_val, 3);
        assert!(hit);
        assert!(out.starts_with("head,XXX"));
        assert!(out.ends_with('\n'));
        assert_eq!(out.len(), 4 + 1 + STREAM_CHUNK_BYTES + 4 * (1 + 5000) + 1);

        // Flat ints exceeding 16 KiB to exercise chunk flush in stream_flat_ints
        let ints = Value::Vector(clj_value::Vector::from_ints((0..4000_i64).collect()));
        let (hit, out) = run_stream(&mut eval, &comma, &ints, 1);
        assert!(hit);
        assert!(out.starts_with("0,1,2,3"));
        assert!(out.ends_with(",3999\n"));

        // Flat doubles exceeding 16 KiB to exercise stream_flat_doubles and chunk flush
        let dbls = Value::Vector(clj_value::Vector::from_flat_doubles(
            (0..3500).map(|i| f64::from(i) + 0.5).collect(),
        ));
        let (hit, out) = run_stream(&mut eval, &comma, &dbls, 1);
        assert!(hit);
        assert!(out.starts_with("0.5,1.5,2.5"));
        assert!(out.ends_with(",3499.5\n"));

        // Flat generic Values (all plain scalar kinds + >= 16 KiB flush in emit_stream_plain)
        let mut vals = vec![
            Value::Str(Arc::from("s")),
            Value::Int(7),
            Value::Char('c'),
            Value::Bool(true),
            Value::Double(1.5),
            Value::Nil,
        ];
        for i in 0..4000_i64 {
            vals.push(Value::Int(i));
        }
        let gvec = Value::Vector(clj_value::Vector::from_vec(vals));
        let (hit, out) = run_stream(&mut eval, &comma, &gvec, 0);
        assert!(hit);
        assert!(out.starts_with("s,7,c,true,1.5,,0,1"));
        assert!(!out.ends_with('\n'));

        // Empty vector with flags = 0 exercises empty flush_stream_buf
        let empty_v = Value::Vector(clj_value::Vector::from_ints(vec![]));
        let (hit, out) = run_stream(&mut eval, &comma, &empty_v, 0);
        assert!(hit);
        assert!(out.is_empty());

        // SplitVecValue
        let sp = Value::Extension(Arc::new(clj_value::SplitVecValue::new(
            Arc::from("alpha beta gamma"),
            Arc::new(vec![(0, 5), (6, 4), (11, 5)]),
        )));
        let (hit, out) = run_stream(&mut eval, &Value::Char('-'), &sp, 1);
        assert!(hit);
        assert_eq!(out, "alpha-beta-gamma\n");

        // Misses: non-fast sep, non-streamable coll (Nil, Chars, Vector with Map), *print-dup*
        let (hit, _) = run_stream(&mut eval, &Value::Int(1), &sp, 3);
        assert!(!hit);
        let (hit, _) = run_stream(&mut eval, &comma, &Value::Nil, 3);
        assert!(!hit);
        let cvec = Value::Vector(clj_value::Vector::from_chars(vec!['a']));
        let (hit, _) = run_stream(&mut eval, &comma, &cvec, 3);
        assert!(!hit);
        let non_plain = Value::Vector(clj_value::Vector::from_vec(vec![Value::Map(
            clj_value::Map::from_kvs_last_wins(vec![]),
        )]));
        let (hit, _) = run_stream(&mut eval, &comma, &non_plain, 3);
        assert!(!hit);

        let dup_id = crate::ns::core_var(&eval, "*print-dup*").expect("*print-dup*");
        let depth = eval.push_binding(
            crate::ns::core_var_handle(dup_id, "*print-dup*"),
            Value::Bool(true),
        );
        let (hit, _) = run_stream(&mut eval, &comma, &sp, 3);
        eval.pop_bindings(depth);
        assert!(!hit);

        eval.eval_source("(defmethod print-method String [s w] (.write w s))")
            .unwrap();
        let (hit, _) = run_stream(&mut eval, &comma, &sp, 3);
        assert!(!hit);
    }
}
