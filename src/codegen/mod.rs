//! turning the functions discovery found into C.
//!
//! every function becomes a C function that can be entered at any of its
//! labels. guest calls are C calls, an svc is a call to the host, and
//! anything the code cannot follow on its own, an unknown target, a full
//! budget, an svc the host has more to do for, returns all the way out to
//! the host, which picks up again from r15.

mod arm;
mod hoist;
mod locals;
mod thumb;
mod vfp;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use crate::discover::{Analysis, Function, Mode, Program};
use crate::overrides::Override;

pub use recomp_abi::HEADER;

/// what the lowering of one instruction may refer to.
pub(crate) struct Scope<'a> {
    /// the labels of the function being written.
    pub labels: &'a BTreeSet<u32>,
    /// the C function that runs each function, by entry with bit 0 set
    /// for Thumb.
    pub functions: &'a BTreeMap<u32, String>,
    /// entries whose C function is a generated function with a `_d(ctx, target)`
    /// direct-call entry point (i.e. not an override).
    pub direct: &'a BTreeSet<u32>,
    /// what the names of the functions start with, which keeps modules apart.
    pub prefix: &'a str,
    /// whether the code moves, so that addresses are offsets from where the
    /// host loaded it.
    pub relative: bool,
    /// the instructions left to the interpreter, which can end the code's
    /// run, so that it gets entered again right after them.
    pub interpreted: &'a std::cell::RefCell<Vec<u32>>,
    /// the loads and stores at a register plus a constant so far.
    pub accesses: &'a std::cell::RefCell<Vec<hoist::Access>>,
    /// the looks at the page tables they share, once worked out.
    pub plan: Option<&'a hoist::Plan>,
}

impl Scope<'_> {
    /// an address as C.
    fn at(&self, address: u32) -> String {
        if self.relative { format!("(module_base + 0x{address:X}u)") } else { format!("0x{address:08X}u") }
    }

    /// a return address as lr holds it, bit 0 set for Thumb, as C.
    fn link(&self, link: u32) -> String {
        if link & 1 != 0 { format!("({} | 1)", self.at(link & !1)) } else { self.at(link) }
    }

    /// the C function that runs the function at target, if there is one.
    fn function(&self, target: u32, thumb: bool) -> Option<String> {
        self.functions.get(&(target | thumb as u32)).cloned()
    }

    /// whether the function at target has a generated `_d(ctx, target)` direct entry.
    fn is_direct(&self, target: u32, thumb: bool) -> bool {
        self.direct.contains(&(target | thumb as u32))
    }

    /// notes a load or store the instruction at makes at a register plus a
    /// constant, and gives the span covering it, when one does.
    fn access(&self, at: u32, base: u32, offset: i32, size: u32, write: bool) -> Option<hoist::Covered> {
        let mut accesses = self.accesses.borrow_mut();
        let ordinal = accesses.iter().rev().take_while(|access| access.at == at).count();
        accesses.push(hoist::Access { at, base, offset, size, write });
        self.plan.and_then(|plan| plan.covered.get(&(at, ordinal)).cloned())
    }
}

fn name(prefix: &str, entry: u32, thumb: bool) -> String {
    format!("{prefix}{}_{entry:08X}", if thumb { 't' } else { 'f' })
}

macro_rules! emit {
    ($out:expr, $($arg:tt)*) => {
        writeln!($out, $($arg)*).unwrap()
    };
}

/// a call, with link the return address as lr holds it, bit 0 set when
/// the caller is Thumb.
fn call(out: &mut String, scope: &Scope, link: u32, target: u32, thumb: bool) -> bool {
    let caller_thumb = link & 1 != 0;
    let lr = scope.link(link);
    let at = scope.at(target);
    if scope.is_direct(target, thumb) {
        let callee = scope.function(target, thumb).expect("direct function has a name");
        emit!(out, "    ctx->r[14] = {lr};");
        if thumb != caller_thumb {
            emit!(out, "    ctx->thumb = {};", thumb as u8);
        }
        emit!(out, "    CALL_DIRECT({callee}_d, {at}, {lr});");
    } else {
        emit!(out, "    ctx->r[14] = {lr}; ctx->r[15] = {at};");
        if thumb != caller_thumb {
            emit!(out, "    ctx->thumb = {};", thumb as u8);
        }
        let callee = scope.function(target, thumb).unwrap_or_else(|| "recomp_call".to_owned());
        emit!(out, "    CALL_RETURNING({callee}, {lr});");
    }
    true
}

/// the words a load or store multiple moves, from p up, a destination for
/// each when loading and a value for each when storing, both as C, through
/// one span for all of them, which code compiled with page tables checks
/// for each, going the usual way where the look found no page.
fn words(out: &mut String, load: bool, words: &[String]) {
    let bytes = words.len() * 4;
    if let [word] = words {
        // nothing to share
        if load {
            emit!(out, "    {word} = mem_read32(ctx, p);");
        } else {
            emit!(out, "    mem_write32(ctx, p, {word});");
        }
        return;
    }
    if load {
        emit!(out, "    {{ const uint8_t *span = mem_read_span(ctx, p, {bytes}u);");
        for (i, destination) in words.iter().enumerate() {
            let delta = i * 4;
            emit!(out, "    {destination} = SPAN_READ32(span, {delta}, p + {delta}u);");
        }
    } else {
        emit!(out, "    {{ uint8_t *span = mem_write_span(ctx, p, {bytes}u);");
        for (i, value) in words.iter().enumerate() {
            let delta = i * 4;
            emit!(out, "    SPAN_WRITE32(span, {delta}, p + {delta}u, {value});");
        }
    }
    emit!(out, "    }}");
}

/// a branch without link, to a label of this function if it is one.
fn jump(out: &mut String, scope: &Scope, target: u32, thumb: bool) -> bool {
    if scope.labels.contains(&target) {
        emit!(out, "    goto L_{target:08X};");
    } else if scope.is_direct(target, thumb) {
        let name = scope.function(target, thumb).expect("direct function has a name");
        emit!(out, "    TAIL_CALL_DIRECT({name}_d, {});", scope.at(target));
    } else if let Some(name) = scope.function(target, thumb) {
        // a tail call
        emit!(out, "    ctx->r[15] = {}; TAIL_CALL({name});", scope.at(target));
    } else {
        emit!(out, "    target = {}; goto dispatch;", scope.at(target));
    }
    false
}

/// instructions per source file, so the files compile in parallel. gcc
/// keeps a whole file in memory, and files of 20,000 took it up to 7.8 GB.
const FILE_SIZE: usize = 5_000;

/// the instructions up to which a function another one holds is still
/// written as a function of its own.
const OWN_FUNCTION: usize = 128;

/// whether a function becomes C, which it does unless its entry turned
/// out not to be code.
pub fn recompiles(entry: u32, function: &Function) -> bool {
    function.labels.contains(&entry)
}

/// an address as the host looks it up, bit 0 set for Thumb.
fn key(address: u32, mode: Mode) -> u32 {
    address | (mode == Mode::Thumb) as u32
}

/// the functions whose code another function already has, each with the
/// entry of the function that runs it. a jump table's cases and the target
/// of a tail call turn up both ways, as functions of their own and inside
/// the function that reaches them.
fn containers(functions: &BTreeMap<u32, &Function>) -> BTreeMap<u32, u32> {
    let mut owners: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for (&entry, function) in functions {
        for &label in &function.labels {
            owners.entry(label).or_default().push(entry);
        }
    }
    // a function only moves into a bigger one, so the links cannot loop
    let rank = |entry: u32| (functions[&entry].instructions.len(), std::cmp::Reverse(entry));
    let mut parent = BTreeMap::new();
    for (&entry, function) in functions {
        let contains = |other: u32| {
            let code = &functions[&other].instructions;
            function.instructions.iter().all(|address| code.binary_search(address).is_ok())
        };
        let best = owners[&entry]
            .iter()
            .copied()
            .filter(|&other| functions[&other].mode == function.mode && rank(other) > rank(entry))
            .filter(|&other| contains(other))
            .max_by_key(|&other| rank(other));
        if let Some(best) = best {
            parent.insert(entry, best);
        }
    }
    parent
        .keys()
        .map(|&entry| {
            let mut container = parent[&entry];
            while let Some(&next) = parent.get(&container) {
                container = next;
            }
            (entry, container)
        })
        .collect()
}

/// a program to write as C, the executable or one of its modules.
pub struct Unit<'a> {
    /// the module's name, None for the executable, whose code does not move.
    pub module: Option<&'a str>,
    pub program: &'a Program,
    pub analysis: &'a Analysis,
}

/// the C sources for the units, the executable first, as file names and
/// contents. the overrides take the place of the functions they replace,
/// which overrides.h lets them still call.
pub fn generate(units: &[Unit], overrides: &[Override]) -> Vec<(String, String)> {
    let mut files = vec![("recomp.h".to_owned(), HEADER.to_owned())];
    let mut sources: Vec<String> = Vec::new();
    let mut source = String::new();
    // the headers the file being written includes
    let mut included = BTreeSet::new();
    let mut size = 0;
    let mut tables = String::from("#include \"recomp.h\"\n");
    let mut modules = String::new();
    // each unit's Origins, the executable's first
    let mut origins = String::new();
    let mut originals = String::new();
    let mut original_headers = BTreeSet::new();

    for (index, unit) in units.iter().enumerate() {
        let prefix = if unit.module.is_some() { format!("m{index:03}_") } else { String::new() };
        let header = format!("{}functions.h", prefix);
        let mut functions: BTreeMap<u32, &Function> =
            unit.analysis.functions.iter().filter(|&(&entry, f)| recompiles(entry, f)).map(|(&e, f)| (e, f)).collect();
        // a small function another one holds still gets a C function of its
        // own, so that calls to it skip the bigger one's way in, its loads
        // and its dispatch
        let containers: BTreeMap<u32, u32> = containers(&functions)
            .into_iter()
            .filter(|(entry, _)| functions[entry].instructions.len() > OWN_FUNCTION)
            .collect();
        let mut names: BTreeMap<u32, String> = functions
            .iter()
            .map(|(&entry, f)| {
                let home = containers.get(&entry).copied().unwrap_or(entry);
                (key(entry, f.mode), name(&prefix, home, f.mode == Mode::Thumb))
            })
            .collect();
        functions.retain(|entry, _| !containers.contains_key(entry));

        let mut direct: BTreeSet<u32> = names.keys().copied().collect();
        // calls go to the functions written by hand, which reach the
        // generated ones through a function that enters them where they
        // replace them
        let replaced: Vec<&Override> = overrides.iter().filter(|o| o.module.as_deref() == unit.module).collect();
        for &item in &replaced {
            direct.remove(&item.address);
            let Some(original) = names.insert(item.address, item.name.clone()) else { continue };
            let address = item.address & !1;
            let at = if unit.module.is_some() { format!("{prefix}base + 0x{address:X}u") } else { format!("0x{address:08X}u") };
            emit!(originals, "static inline uint32_t {}(Context *ctx) {{", item.original);
            emit!(originals, "    ctx->r[15] = {at};");
            emit!(originals, "    ctx->thumb = {};", item.address & 1);
            emit!(originals, "    return {original}(ctx);");
            emit!(originals, "}}\n");
            original_headers.insert(header.clone());
        }

        let mut prototypes = String::new();
        if unit.module.is_some() {
            emit!(prototypes, "extern uint32_t {prefix}base;");
        }
        emit!(prototypes, "extern RECOMP_HIDDEN uint8_t {prefix}recomp_stale[];");
        emit!(prototypes, "extern RECOMP_HIDDEN uint32_t {prefix}recomp_starts[];");
        for item in &replaced {
            emit!(prototypes, "uint32_t {}(Context *ctx);", item.name);
        }
        for (&entry, function) in &functions {
            let base = name(&prefix, entry, function.mode == Mode::Thumb);
            emit!(prototypes, "uint32_t {base}(Context *ctx);");
            emit!(prototypes, "RECOMP_HIDDEN uint32_t {base}_d(Context *ctx, uint32_t target);");
        }
        files.push((header.clone(), prototypes));

        let include = format!("#include \"{header}\"\n\n");
        // each function's labels with those after what it interprets
        let mut resumed: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
        for (number, (&entry, function)) in functions.iter().enumerate() {
            if source.is_empty() {
                source.push_str("#include \"recomp.h\"\n");
            }
            if included.insert(index) {
                source.push_str(&include);
            }
            // written once to see what goes to the interpreter, the code
            // can stop after any of those, and then again with a label
            // after each, where the host comes back in
            // along with the loads and stores, and where each instruction's
            // C is, which the looks at the page tables they can share come
            // from
            let interpreted = std::cell::RefCell::new(Vec::new());
            let accesses = std::cell::RefCell::new(Vec::new());
            let relative = unit.module.is_some();
            let scope = Scope {
                labels: &function.labels,
                functions: &names,
                direct: &direct,
                prefix: &prefix,
                relative,
                interpreted: &interpreted,
                accesses: &accesses,
                plan: None,
            };
            let (mut body, mut pieces) = (String::new(), Vec::new());
            write_body(&mut body, unit.program, &scope, entry, function, number, None, Some(&mut pieces));
            let mut resumable = (*function).clone();
            let mut checked = BTreeSet::new();
            checked.insert(entry);
            for &label in &function.labels {
                if names.contains_key(&key(label, function.mode)) {
                    checked.insert(label);
                }
            }
            for address in interpreted.take() {
                let at = function.instructions.iter().position(|&a| a == address);
                if let Some(&next) = at.and_then(|i| function.instructions.get(i + 1)) {
                    resumable.labels.insert(next);
                    checked.insert(next);
                }
            }
            let lowered: Vec<(u32, &str)> = pieces.iter().map(|(at, range)| (*at, &body[range.clone()])).collect();
            for (idx, &(at, text)) in lowered.iter().enumerate() {
                if text.contains("SVC(") || text.contains("SVC_TICK(") || text.contains("SVC_WAIT(") || text.contains("SVC_RELEASE(") {
                    if let Some(&(next, _)) = lowered.get(idx + 1) {
                        checked.insert(next);
                    }
                }
                if text.contains("goto dispatch;") || text.contains("JUMP_TO(") {
                    // an indirect jump / switch table inside this function may
                    // branch backwards to any label in the function
                    checked.extend(resumable.labels.iter().copied());
                }
                let mut rest = text;
                while let Some(pos) = rest.find("goto L_") {
                    let hex = &rest[pos + 7..];
                    if hex.len() >= 8 {
                        if let Ok(target) = u32::from_str_radix(&hex[..8], 16) {
                            if target <= at {
                                checked.insert(target);
                            }
                        }
                    }
                    rest = &rest[pos + 7..];
                }
            }
            let plan = hoist::plan(&resumable.labels, &lowered, &accesses.take());
            let scope = Scope {
                labels: &resumable.labels,
                functions: &names,
                direct: &direct,
                prefix: &prefix,
                relative,
                interpreted: &interpreted,
                accesses: &accesses,
                plan: Some(&plan),
            };
            write_function(&mut source, unit.program, &scope, entry, &resumable, number, &checked);
            resumed.insert(entry, resumable.labels);
            size += function.instructions.len();
            if size >= FILE_SIZE {
                sources.push(std::mem::take(&mut source));
                included.clear();
                size = 0;
            }
        }

        // every label the host can resume at, preferring the function that
        // starts there
        let mut entries: BTreeMap<u32, (String, u32)> = BTreeMap::new();
        for (number, (&entry, function)) in functions.iter().enumerate() {
            let owner = (name(&prefix, entry, function.mode == Mode::Thumb), number as u32);
            for &label in resumed.get(&entry).unwrap_or(&function.labels) {
                let slot = entries.entry(key(label, function.mode)).or_insert_with(|| owner.clone());
                if label == entry {
                    slot.clone_from(&owner);
                }
            }
        }
        for item in &replaced {
            entries.insert(item.address, (item.name.clone(), recomp_abi::NO_ORIGIN));
        }
        tables.push_str(&include);
        let table = match unit.module {
            Some(module) => {
                emit!(tables, "uint32_t {prefix}base;");
                emit!(
                    modules,
                    "    {{\"{module}\", &{prefix}base, 0x{:X}u, {}, {prefix}entries}},",
                    unit.program.text.end(),
                    entries.len()
                );
                format!("static const Entry {prefix}entries[]")
            }
            None => {
                emit!(tables, "RECOMP_EXPORT const uint32_t recomp_entry_count = {};", entries.len());
                "RECOMP_EXPORT const Entry recomp_entries[]".to_owned()
            }
        };
        emit!(tables, "{table} = {{");
        for (label, (owner, _)) in &entries {
            emit!(tables, "    {{0x{label:08X}u, {owner}}},");
        }
        emit!(tables, "}};\n");
        write_origins(&mut tables, &mut origins, &prefix, unit.program, &functions, &entries);
    }
    if !source.is_empty() {
        sources.push(source);
    }

    emit!(tables, "RECOMP_EXPORT const uint32_t recomp_abi = RECOMP_ABI;");
    emit!(tables, "RECOMP_EXPORT const uint32_t recomp_generation = {}u;", recomp_abi::GENERATION);
    emit!(tables, "RECOMP_EXPORT const uint32_t recomp_memory = RECOMP_MEMORY;");
    emit!(tables, "RECOMP_EXPORT const uint32_t recomp_module_count = {};", units.len() - 1);
    emit!(tables, "RECOMP_EXPORT const Module recomp_modules[] = {{\n{modules}}};");
    emit!(tables, "RECOMP_EXPORT const Origins recomp_origins[] = {{\n{origins}}};");
    files.push(("entries.c".to_owned(), tables));
    if !overrides.is_empty() {
        let mut header = String::from("/* what overrides include, see docs/overrides.md. */\n\n#include \"recomp.h\"\n");
        for included in &original_headers {
            emit!(header, "#include \"{included}\"");
        }
        emit!(header, "\n/* the generated functions the overrides replace. */\n\n{originals}");
        files.push(("overrides.h".to_owned(), header));
    }
    files.extend(sources.into_iter().enumerate().map(|(i, source)| (format!("code{i:03}.c"), source)));
    files
}

/// the stretches of code a function was made from, as runs of instructions
/// one right after another.
fn spans(program: &Program, function: &Function) -> Vec<(u32, u32)> {
    let mut spans: Vec<(u32, u32)> = Vec::new();
    for &address in &function.instructions {
        let size = if function.mode == Mode::Thumb {
            let op = program.text.read16(address).unwrap_or(0);
            crate::thumb::decode(op, program.text.read16(address + 2), address).1
        } else {
            4
        };
        match spans.last_mut() {
            Some(last) if last.1 == address => last.1 = address + size,
            _ => spans.push((address, address + size)),
        }
    }
    spans
}

/// a unit's stale flags and the tables saying what its functions were
/// made from, with its Origins added to origins. the code is cut into pieces
/// wherever a function's code starts or ends, so that the host hashes every
/// byte once, functions holding the code of others as they do.
fn write_origins(
    tables: &mut String,
    origins: &mut String,
    prefix: &str,
    program: &Program,
    functions: &BTreeMap<u32, &Function>,
    entries: &BTreeMap<u32, (String, u32)>,
) {
    let count = functions.len();
    emit!(tables, "RECOMP_HIDDEN uint8_t {prefix}recomp_stale[{}];", count.max(1));
    let starts: Vec<String> = functions.keys().map(|entry| format!("0x{entry:08X}u")).collect();
    emit!(tables, "RECOMP_HIDDEN uint32_t {prefix}recomp_starts[{}] = {{{}}};", count.max(1), starts.join(", "));
    let spans: Vec<Vec<(u32, u32)>> = functions.values().map(|function| spans(program, function)).collect();
    let pieces = pieces(spans.iter().flatten().copied());
    if pieces.is_empty() {
        emit!(origins, "    {{0, 0, 0, 0, 0, 0, {prefix}recomp_stale, {prefix}recomp_starts}},");
        return;
    }

    emit!(tables, "static const Piece {prefix}origin_pieces[] = {{");
    let at = |address: u32| address.wrapping_sub(program.text.base) as usize;
    for &(start, end) in &pieces {
        let mut hash = recomp_abi::CodeHash::default();
        hash.add(program.text.bytes.get(at(start)..at(end)).unwrap_or_default());
        emit!(tables, "    {{0x{start:08X}u, 0x{end:08X}u, 0x{:016X}ull}},", hash.value());
    }
    emit!(tables, "}};");
    let (mut made, mut runs) = (String::new(), Vec::new());
    for (spans, entry) in spans.iter().zip(functions.keys()) {
        emit!(made, "    {{{}, {}, 0x{entry:08X}u}},", runs.len(), spans.len());
        for &(start, end) in spans {
            let first = pieces.partition_point(|&(piece, _)| piece < start);
            let last = pieces.partition_point(|&(piece, _)| piece < end);
            runs.push((first, last));
        }
    }
    emit!(tables, "static const Origin {prefix}origin_functions[] = {{\n{made}}};");
    emit!(tables, "static const Run {prefix}origin_runs[] = {{");
    for (first, end) in runs {
        emit!(tables, "    {{{first}, {end}}},");
    }
    emit!(tables, "}};");
    emit!(tables, "static const uint32_t {prefix}origin_owners[] = {{");
    for (_, owner) in entries.values() {
        emit!(tables, "    {owner}u,");
    }
    emit!(tables, "}};\n");
    emit!(
        origins,
        "    {{{count}, {}, {prefix}origin_pieces, {prefix}origin_functions, {prefix}origin_runs, {prefix}origin_owners, {prefix}recomp_stale, {prefix}recomp_starts}},",
        pieces.len()
    );
}

/// the pieces spans cut the code into, in order and without overlaps: the
/// code some span covers, cut wherever any of them starts or ends.
fn pieces(spans: impl Iterator<Item = (u32, u32)>) -> Vec<(u32, u32)> {
    let mut spans: Vec<(u32, u32)> = spans.collect();
    spans.sort_unstable();
    let cuts: BTreeSet<u32> = spans.iter().flat_map(|&(start, end)| [start, end]).collect();
    let mut pieces = Vec::new();
    let mut covered: Option<(u32, u32)> = None;
    // each stretch covered without a gap, cut at every start and end in it
    let cut = |(start, end): (u32, u32), pieces: &mut Vec<(u32, u32)>| {
        let mut from = start;
        for &at in cuts.range(start + 1..end) {
            pieces.push((from, at));
            from = at;
        }
        pieces.push((from, end));
    };
    for (start, end) in spans {
        match covered {
            Some((from, to)) if start <= to => covered = Some((from, to.max(end))),
            _ => {
                if let Some(stretch) = covered {
                    cut(stretch, &mut pieces);
                }
                covered = Some((start, end));
            }
        }
    }
    if let Some(stretch) = covered {
        cut(stretch, &mut pieces);
    }
    pieces
}

/// a function, the number-th of its unit.
fn write_function(
    out: &mut String,
    program: &Program,
    scope: &Scope,
    entry: u32,
    function: &Function,
    number: usize,
    checked: &BTreeSet<u32>,
) {
    let thumb = function.mode == Mode::Thumb;
    let base = name(scope.prefix, entry, thumb);
    emit!(out, "RECOMP_HIDDEN uint32_t {base}_d(Context *ctx, uint32_t target) {{");
    emit!(out, "    STACK_CHECK_AT(target);");
    let mut body = String::new();
    write_body(&mut body, program, scope, entry, function, number, Some(checked), None);
    out.push_str(&locals::keep(&body));
    emit!(out, "}}");
    out.push_str(locals::RESET);
    emit!(out, "uint32_t {base}(Context *ctx) {{ return {base}_d(ctx, ctx->r[15]); }}\n");
}

/// what a function does, between its braces, noting where each
/// instruction's C is in it when pieces is given.
#[allow(clippy::too_many_arguments)]
fn write_body(
    out: &mut String,
    program: &Program,
    scope: &Scope,
    entry: u32,
    function: &Function,
    number: usize,
    checked: Option<&BTreeSet<u32>>,
    mut pieces: Option<&mut Vec<(u32, std::ops::Range<usize>)>>,
) {
    let thumb = function.mode == Mode::Thumb;
    let state = if thumb { "ctx->thumb" } else { "!ctx->thumb" };
    if scope.relative {
        emit!(out, "    const uint32_t module_base = {}base;", scope.prefix);
    }
    emit!(out, "    uint32_t resume = 0;");
    // a function is only ever entered in its own state, callers and the
    // host's lookups see to that, so the entry needs no look at thumb
    // its start comes from memory, where the host puts an address nothing
    // starts at once the function is stale, so that calls pay for the check
    // with nothing more than the compare they make anyway, and whatever
    // misses goes past the flag
    let prefix = scope.prefix;
    let start = if scope.relative { format!("(module_base + {prefix}recomp_starts[{number}])") } else { format!("{prefix}recomp_starts[{number}]") };
    emit!(out, "    if (LIKELY(target == {start})) goto L_{entry:08X};");
    emit!(out, "    STALE_CHECK_AT({prefix}recomp_stale[{number}], target)");
    emit!(out, "dispatch:");
    let offset = if scope.relative { "target - module_base" } else { "target" };
    emit!(out, "    if ({state}) switch ({offset}) {{");
    for label in &function.labels {
        emit!(out, "    case 0x{label:08X}u: goto L_{label:08X};");
    }
    emit!(out, "    }}");
    // somewhere else, the host knows where
    emit!(out, "    ctx->r[15] = target;");
    emit!(out, "    TAIL_CALL(recomp_call);");
    // where the calls that come back anywhere else go
    emit!(out, "    RETURNED_ELSEWHERE();");

    let instructions = &function.instructions;
    for (i, &address) in instructions.iter().enumerate() {
        if function.labels.contains(&address) {
            let run = instructions[i + 1..].iter().take_while(|a| !function.labels.contains(a)).count() + 1;
            emit!(out, "L_{address:08X}:");
            if checked.is_none_or(|set| set.contains(&address)) {
                emit!(out, "    BLOCK({}, {run});", scope.at(address));
            } else {
                emit!(out, "    BUDGET_LEFT -= {run};");
            }
        }
        let start = out.len();
        let (continues, size) = if thumb {
            let op = program.text.read16(address).unwrap_or(0) as u32;
            let second = program.text.read16(address + 2).unwrap_or(0) as u32;
            let size = crate::thumb::decode(op as u16, Some(second as u16), address).1;
            emit!(out, "    /* {address:08X} {op:04X} */");
            take_spans(out, scope, address);
            (thumb::lower(out, scope, address, op, second), size)
        } else {
            let op = program.text.read32(address).unwrap_or(0);
            emit!(out, "    /* {address:08X} {op:08X} */");
            // before the condition, which may skip the instruction, but not
            // the ones after it that use the span too
            take_spans(out, scope, address);
            (arm::lower(out, scope, address, op), 4)
        };
        if let Some(pieces) = pieces.as_mut() {
            pieces.push((address, start..out.len()));
        }
        let next = address + size;
        if continues && instructions.get(i + 1) != Some(&next) {
            emit!(out, "    target = {}; goto dispatch;", scope.at(next));
        }
    }
    emit!(out, "    OUT_OF_BUDGET();");
}

/// the looks at the page tables to take before the instruction at address.
fn take_spans(out: &mut String, scope: &Scope, address: u32) {
    for span in scope.plan.and_then(|plan| plan.before.get(&address)).into_iter().flatten() {
        emit!(out, "{}", hoist::take(span));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discover::{self, Source};
    use crate::image::Segment;

    const BASE: u32 = 0x0010_0000;

    /// the files for ARM code at BASE, entered at its start.
    fn files(words: &[u32], overrides: &[Override]) -> BTreeMap<String, String> {
        let program = Program {
            text: Segment { base: BASE, bytes: words.iter().flat_map(|w| w.to_le_bytes()).collect() },
            seeds: vec![(BASE, Source::Entry)],
            slots: None,
        };
        let analysis = discover::analyze(&program);
        let units = [Unit { module: None, program: &program, analysis: &analysis }];
        generate(&units, overrides).into_iter().collect()
    }

    /// the files for a function that calls another, the callee replaced.
    fn generated(overrides: &[Override]) -> BTreeMap<String, String> {
        // bl BASE + 8, bx lr, bx lr
        files(&[0xEB00_0000, 0xE12F_FF1E, 0xE12F_FF1E], overrides)
    }

    /// the compiler's memory estimate finds the functions written here.
    #[test]
    fn a_functions_length_counts_in_its_files_estimate() {
        let files = files(&[0xE92D_4030, 0xED2D_8B02, 0xECBD_8B02, 0xE8BD_8030], &[]);
        let code = &files["code000.c"];
        let start = code.find("RECOMP_HIDDEN uint32_t f_00100000_d(").unwrap();
        let length = code[start..].find("\n}\n").unwrap() + "\n}".len();
        assert_eq!(crate::compile::largest_function(code.as_bytes()), length);
    }

    #[test]
    fn multiple_transfers_share_one_pointer_for_all_their_words() {
        // push {r4, r5, lr}, vpush {d8}, vpop {d8}, pop {r4, r5, pc}
        let files = files(&[0xE92D_4030, 0xED2D_8B02, 0xECBD_8B02, 0xE8BD_8030], &[]);
        let code = &files["code000.c"];
        assert!(code.contains("mem_write_span(ctx, p, 12u)"));
        assert!(code.contains("SPAN_WRITE32(span, 8, p + 8u, reg14_);"));
        assert!(code.contains("mem_write_span(ctx, p, 8u)"));
        assert!(code.contains("mem_read_span(ctx, p, 12u)"));
        assert!(code.contains("next = SPAN_READ32(span, 8, p + 8u);"));
        assert!(code.contains("RETURN_TO_A(next);"));

        compiles("transfers", &files, &["code000.c"]);
    }

    /// two loads and two stores off r4 take one look each way, before the
    /// first of them, and go through the spans, delta bytes in.
    #[test]
    fn accesses_off_one_register_share_a_look() {
        // ldr r0, [r4, #4], ldr r1, [r4, #8], str r0, [r4, #12],
        // strh r1, [r4, #16], bx lr
        let files = files(&[0xE594_0004, 0xE594_1008, 0xE584_000C, 0xE1C4_11B0, 0xE12F_FF1E], &[]);
        let code = &files["code000.c"];
        let read = code.find("const uint8_t *hs0_ = mem_read_span(ctx, reg4_ + 0x4u, 8u);").expect("a look for the loads");
        let write = code.find("uint8_t *hs1_ = mem_write_span(ctx, reg4_ + 0xCu, 6u);").expect("a look for the stores");
        let first = code.find("SPAN_READ32(hs0_, 0, oa)").expect("the first load through it");
        assert!(read < first && write < first);
        assert!(code.contains("SPAN_READ32(hs0_, 4, oa)"));
        assert!(code.contains("SPAN_WRITE32(hs1_, 0, oa, reg0_)"));
        assert!(code.contains("SPAN_WRITE16(hs1_, 4, oa, (uint16_t)reg1_)"));

        compiles("hoist", &files, &["code000.c"]);
    }

    /// the code goes on after an svc, which the host ran, into the next
    /// instruction, where the host comes back in when it stops instead.
    /// GetSystemTick, WaitSynchronizationN and ReleaseMutex are ones the
    /// code can answer itself.
    #[test]
    fn an_svc_goes_on_to_the_next_instruction() {
        // svceq 0x28, svc 0x32, bx lr
        let plain = files(&[0x0F00_0028, 0xEF00_0032, 0xE12F_FF1E], &[]);
        let code = &plain["code000.c"];
        let conditional = code.find("SVC_TICK(0x00100004u, 0u);").expect("the first svc");
        let svc = code.find("SVC(0x00100008u, 0x32u);").expect("the second svc");
        let next = code.find("L_00100008:").expect("a label after it");
        assert!(conditional < svc && svc < next);
        assert!(!code[svc..next].contains("goto"), "{}", &code[svc..next]);

        // Thumb: svc 0x28, bx lr
        let program = Program {
            text: Segment { base: BASE, bytes: [0xDF28u16, 0x4770].iter().flat_map(|h| h.to_le_bytes()).collect() },
            seeds: vec![(BASE | 1, Source::Entry)],
            slots: None,
        };
        let analysis = discover::analyze(&program);
        let units = [Unit { module: None, program: &program, analysis: &analysis }];
        let thumb: BTreeMap<String, String> = generate(&units, &[]).into_iter().collect();
        assert!(thumb["code000.c"].contains("SVC_TICK(0x00100002u, 1u);"), "{}", thumb["code000.c"]);

        // svc 0x25, svc 0x14, bx lr, and the same in Thumb
        let mutex = files(&[0xEF00_0025, 0xEF00_0014, 0xE12F_FF1E], &[]);
        assert!(mutex["code000.c"].contains("SVC_WAIT(0x00100004u, 0u);"), "{}", mutex["code000.c"]);
        assert!(mutex["code000.c"].contains("SVC_RELEASE(0x00100008u, 0u);"), "{}", mutex["code000.c"]);
        let program = Program {
            text: Segment { base: BASE, bytes: [0xDF25u16, 0xDF14, 0x4770].iter().flat_map(|h| h.to_le_bytes()).collect() },
            seeds: vec![(BASE | 1, Source::Entry)],
            slots: None,
        };
        let analysis = discover::analyze(&program);
        let units = [Unit { module: None, program: &program, analysis: &analysis }];
        let thumb_mutex: BTreeMap<String, String> = generate(&units, &[]).into_iter().collect();
        assert!(thumb_mutex["code000.c"].contains("SVC_WAIT(0x00100002u, 1u);"), "{}", thumb_mutex["code000.c"]);
        assert!(thumb_mutex["code000.c"].contains("SVC_RELEASE(0x00100004u, 1u);"), "{}", thumb_mutex["code000.c"]);

        compiles("svc", &plain, &["code000.c"]);
        compiles("thumb-svc", &thumb, &["code000.c"]);
        compiles("mutex-svc", &mutex, &["code000.c"]);
        compiles("thumb-mutex-svc", &thumb_mutex, &["code000.c"]);
    }

    /// a call checks where the callee came back to with one compare against
    /// its link, Thumb in bit 0, and every function starts by checking the
    /// stack, and keeps one way on for the calls that came back elsewhere.
    #[test]
    fn calls_compare_where_the_callee_came_back_to() {
        // bl BASE + 8, bx lr, bx lr
        let files = generated(&[]);
        let code = &files["code000.c"];
        assert!(code.contains("RECOMP_HIDDEN uint32_t f_00100000_d(Context *ctx, uint32_t target) {\n    STACK_CHECK_AT(target);"));
        assert!(code.contains("CALL_DIRECT(f_00100008_d, 0x00100008u, 0x00100004u);"));
        assert!(code.contains("    TAIL_CALL(recomp_call);\n    RETURNED_ELSEWHERE();"));
        assert!(!code.contains("RETURNED("));
        assert!(files["functions.h"].contains("uint32_t f_00100008(Context *ctx);"));
        assert!(files["functions.h"].contains("RECOMP_HIDDEN uint32_t f_00100008_d(Context *ctx, uint32_t target);"));

        // Thumb: bl BASE + 6 (two halves), bx lr, bx lr
        let program = Program {
            text: Segment { base: BASE, bytes: [0xF000u16, 0xF801, 0x4770, 0x4770].iter().flat_map(|h| h.to_le_bytes()).collect() },
            seeds: vec![(BASE | 1, Source::Entry)],
            slots: None,
        };
        let analysis = discover::analyze(&program);
        let units = [Unit { module: None, program: &program, analysis: &analysis }];
        let thumb: BTreeMap<String, String> = generate(&units, &[]).into_iter().collect();
        assert!(thumb["code000.c"].contains("CALL_DIRECT(t_00100006_d, 0x00100006u, (0x00100004u | 1));"), "{}", thumb["code000.c"]);
        compiles("calls", &files, &["code000.c"]);
        compiles("thumb-calls", &thumb, &["code000.c"]);
    }

    /// guest code run for real, through a host as small as one can be. a
    /// callee that comes back somewhere other than its link sends the
    /// caller on from there, and recursion deeper than the C stack the host
    /// gives unwinds to the host, which carries on from where it stopped.
    #[cfg(feature = "host")]
    #[test]
    fn calls_come_back_and_unwind() {
        use recomp_abi::{Code, Context, Host, Library, EXIT_NONE, EXIT_UNWIND, STOPPED};
        use std::sync::atomic::{AtomicBool, Ordering};

        static WRONG: AtomicBool = AtomicBool::new(false);
        // nothing should need the host but lookups
        fn wrong() {
            WRONG.store(true, Ordering::Relaxed);
        }
        unsafe extern "C" fn interpret(ctx: *mut Context, _: u32, _: u32) {
            wrong();
            (*ctx).exit = EXIT_UNWIND;
        }
        unsafe extern "C" fn svc(ctx: *mut Context, _: u32) {
            wrong();
            (*ctx).exit = EXIT_UNWIND;
        }
        unsafe extern "C" fn lookup(ctx: *mut Context, address: u32) -> Option<Code> {
            (*((*ctx).user as *const Library)).lookup(address)
        }
        static HOST: Host = Host::for_views(interpret, lookup, svc);

        let words: [u32; 18] = [
            // f: push {lr}, mov r0, #0, bl g, add r0, r0, #1, bl h,
            // add r0, r0, #100, pop {pc}
            0xE52D_E004, 0xE3A0_0000, 0xEB00_0003, 0xE280_0001, 0xEB00_0003, 0xE280_0064, 0xE49D_F004,
            // g: add lr, lr, #8, bx lr, back past f's add and bl h
            0xE28E_E008, 0xE12F_FF1E,
            // h: add r0, r0, #200, bx lr
            0xE280_00C8, 0xE12F_FF1E,
            // r: cmp r0, #0, bxeq lr, push {lr}, sub r0, r0, #1, bl r,
            // add r1, r1, #1, pop {pc}
            0xE350_0000, 0x012F_FF1E, 0xE52D_E004, 0xE240_0001, 0xEBFF_FFFA, 0xE281_1001, 0xE49D_F004,
        ];
        let program = Program {
            text: Segment { base: BASE, bytes: words.iter().flat_map(|w| w.to_le_bytes()).collect() },
            seeds: vec![(BASE, Source::Entry), (BASE + 0x2C, Source::Entry)],
            slots: None,
        };
        let library = library("run", &program);

        // the guest stack, which the code reaches directly
        const STACK_TOP: u32 = 0x0810_0000;
        let (_stack, view) = memory_at(STACK_TOP - 0x8_0000, 0x8_0000);
        let (mut vfp, mut fpscr) = ([0u32; 32], 0u32);
        let mut ctx = Context {
            r: [0; 16],
            n: 0,
            z: 0,
            c: 0,
            v: 0,
            q: 0,
            thumb: 0,
            ge: 0,
            exclusive: 0,
            budget: 0,
            exit: 0,
            svc: 0,
            depth: 0,
            exclusive_address: 0,
            tls: 0,
            read_view: view.base(),
            write_view: view.base(),
            vfp: vfp.as_mut_ptr(),
            fpscr: &mut fpscr,
            host: &HOST,
            user: &library as *const Library as *mut std::ffi::c_void,
            stack_limit: 0,
            tick_end: 0,
            tick_last: 0,
            tick_floor: i32::MAX,
            tick_cost: 0,
            tick_at: recomp_abi::NO_TICKS,
            ticks: 0,
            wait_at: recomp_abi::NO_TICKS,
            release_at: recomp_abi::NO_TICKS,
            held: 0,
            holding: 0,
            held_floor: recomp_abi::NOTHING_HELD,
            done: 0,
            trail: [0; recomp_abi::TRAIL],
        };
        // where the guest returns to the host, which no code is at
        const DONE: u32 = 0x0020_0000;
        // runs from r15 until the guest returns to DONE, counting how many
        // times the host entered the code and how many of those unwound
        let run = |ctx: &mut Context| {
            let (mut entries, mut unwound) = (0, 0);
            while ctx.r[15] != DONE {
                let code = library.lookup(ctx.r[15] | ctx.thumb as u32).expect("code for r15");
                ctx.exit = EXIT_NONE;
                ctx.budget = i32::MAX;
                ctx.stack_limit = recomp_abi::stack_limit();
                // SAFETY: the code came from the library, and the context
                // has what it needs
                let back = unsafe { code(ctx) };
                entries += 1;
                match ctx.exit {
                    EXIT_NONE => assert_eq!(back, ctx.r[15]),
                    EXIT_UNWIND => {
                        assert_eq!(back, STOPPED);
                        assert_eq!(ctx.r[15], BASE + 0x2C, "unwound on the way into r");
                        unwound += 1;
                    }
                    other => panic!("exit {other}"),
                }
            }
            (entries, unwound)
        };

        ctx.r[13] = STACK_TOP;
        ctx.r[14] = DONE;
        ctx.r[15] = BASE;
        let (entries, unwound) = run(&mut ctx);
        // g came back past the add and the call to h
        assert_eq!(ctx.r[0], 100);
        assert_eq!((entries, unwound, ctx.r[13]), (1, 0, STACK_TOP));

        let deep = 60_000;
        ctx.r[0] = deep;
        ctx.r[1] = 0;
        ctx.r[14] = DONE;
        ctx.r[15] = BASE + 0x2C;
        let (entries, unwound) = run(&mut ctx);
        assert_eq!((ctx.r[0], ctx.r[1], ctx.r[13]), (0, deep, STACK_TOP));
        assert!(unwound >= 1 && entries > unwound, "{entries} entries, {unwound} unwound");
        assert!(!WRONG.load(Ordering::Relaxed), "the code asked the host for more than lookups");
    }

    /// a loop that reads what its last turn wrote, run through a view for
    /// reads and another for writes of the same memory, as the host gives
    /// them: the compiler, seeing two addresses, must not take the reads for
    /// other bytes than the writes, vectorizing the loop to read ahead of
    /// them. this is how Mersenne Twister seeds its state.
    #[cfg(feature = "host")]
    #[test]
    fn a_read_sees_the_write_before_it_through_the_other_view() {
        use recomp_abi::view::{Access, Shared, View};
        use recomp_abi::{Code, Context, Host, Library, EXIT_NONE};

        unsafe extern "C" fn interpret(_: *mut Context, _: u32, _: u32) {
            panic!("nothing to interpret");
        }
        unsafe extern "C" fn svc(_: *mut Context, _: u32) {
            panic!("no svcs");
        }
        unsafe extern "C" fn lookup(ctx: *mut Context, address: u32) -> Option<Code> {
            (*((*ctx).user as *const Library)).lookup(address)
        }
        static HOST: Host = Host::for_views(interpret, lookup, svc);

        // r0 the state, r1 the words after the first, r5 the multiplier:
        // mov r2, #1
        // turn: add r3, r0, r2, lsl #2, ldr r12, [r3, #-4],
        // eor r12, r12, r12, lsr #30, mla r12, r12, r5, r2, str r12, [r3],
        // add r2, r2, #1, subs r1, r1, #1, bne turn, bx lr
        // counting down, so the compiler knows how many turns there are
        let words: [u32; 10] =
            [0xE3A0_2001, 0xE080_3102, 0xE513_C004, 0xE02C_CF2C, 0xE02C_259C, 0xE583_C000, 0xE282_2001, 0xE251_1001, 0x1AFF_FFF7, 0xE12F_FF1E];
        let program = Program {
            text: Segment { base: BASE, bytes: words.iter().flat_map(|w| w.to_le_bytes()).collect() },
            seeds: vec![(BASE, Source::Entry)],
            slots: None,
        };
        let library = library("views", &program);

        const STATE: u32 = 0x0810_0000;
        const LENGTH: usize = 624;
        const MULTIPLIER: u32 = 0x6C07_8965;
        let shared = Shared::new(0x1000).expect("memory for the guest");
        let mut view = View::new().expect("a view");
        view.map(STATE as usize, &shared, 0, 0x1000, Access::ReadWrite).expect("the state");
        let seed = 0x208A_ED6Au32;
        // SAFETY: the start of the memory just made
        unsafe { shared.as_ptr().cast::<u32>().write_unaligned(seed) };

        let (mut vfp, mut fpscr) = ([0u32; 32], 0u32);
        let mut ctx = Context {
            r: [0; 16],
            n: 0,
            z: 0,
            c: 0,
            v: 0,
            q: 0,
            thumb: 0,
            ge: 0,
            exclusive: 0,
            budget: i32::MAX,
            exit: EXIT_NONE,
            svc: 0,
            depth: 0,
            exclusive_address: 0,
            tls: 0,
            read_view: view.base(),
            write_view: view.base(),
            vfp: vfp.as_mut_ptr(),
            fpscr: &mut fpscr,
            host: &HOST,
            user: &library as *const Library as *mut std::ffi::c_void,
            stack_limit: recomp_abi::stack_limit(),
            tick_end: 0,
            tick_last: 0,
            tick_floor: i32::MAX,
            tick_cost: 0,
            tick_at: recomp_abi::NO_TICKS,
            ticks: 0,
            wait_at: recomp_abi::NO_TICKS,
            release_at: recomp_abi::NO_TICKS,
            held: 0,
            holding: 0,
            held_floor: recomp_abi::NOTHING_HELD,
            done: 0,
            trail: [0; recomp_abi::TRAIL],
        };
        const DONE: u32 = 0x0020_0000;
        (ctx.r[0], ctx.r[1], ctx.r[5], ctx.r[14], ctx.r[15]) = (STATE, LENGTH as u32 - 1, MULTIPLIER, DONE, BASE);
        let code = library.lookup(BASE).expect("code for the loop");
        // SAFETY: the code came from the library, and the context has what
        // it needs
        let back = unsafe { code(&mut ctx) };
        assert_eq!((ctx.exit, back), (EXIT_NONE, DONE));

        let mut want = vec![seed];
        for i in 1..LENGTH as u32 {
            let last = want[want.len() - 1];
            want.push(MULTIPLIER.wrapping_mul(last ^ (last >> 30)).wrapping_add(i));
        }
        // SAFETY: the memory the code wrote, LENGTH words of it
        let got: Vec<u32> = (0..LENGTH).map(|i| unsafe { shared.as_ptr().cast::<u32>().add(i).read_unaligned() }).collect();
        assert_eq!(got, want);
    }

    /// the same loop compiled with page tables, its state on a page the
    /// read table has and the write table hasn't: each read goes to the
    /// page, each write to the host, and the code says it was compiled so.
    #[cfg(feature = "host")]
    #[test]
    fn code_compiled_with_page_tables_goes_through_them() {
        use recomp_abi::{Code, Context, Host, Library, Memory, EXIT_NONE};
        use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

        const STATE: u32 = 0x0810_0000;
        const LENGTH: usize = 624;
        const MULTIPLIER: u32 = 0x6C07_8965;
        // the state page, which the host writes for the code
        static PAGE: AtomicPtr<u8> = AtomicPtr::new(std::ptr::null_mut());
        static WRITES: AtomicU32 = AtomicU32::new(0);
        unsafe extern "C" fn interpret(_: *mut Context, _: u32, _: u32) {
            panic!("nothing to interpret");
        }
        unsafe extern "C" fn svc(_: *mut Context, _: u32) {
            panic!("no svcs");
        }
        unsafe extern "C" fn lookup(ctx: *mut Context, address: u32) -> Option<Code> {
            (*((*ctx).user as *const Library)).lookup(address)
        }
        unsafe extern "C" fn read(_: *mut Context, address: u32) -> u32 {
            panic!("a read of 0x{address:08X} the read table has the page for");
        }
        unsafe extern "C" fn write(_: *mut Context, address: u32, value: u32) {
            assert_eq!(address & !0xFFF, STATE, "a write off the state page");
            WRITES.fetch_add(1, Ordering::Relaxed);
            PAGE.load(Ordering::Relaxed).add((address & 0xFFF) as usize).cast::<u32>().write_unaligned(value);
        }
        static HOST: Host = Host { read32: Some(read), write32: Some(write), ..Host::for_views(interpret, lookup, svc) };

        // as in a_read_sees_the_write_before_it_through_the_other_view
        let words: [u32; 10] =
            [0xE3A0_2001, 0xE080_3102, 0xE513_C004, 0xE02C_CF2C, 0xE02C_259C, 0xE583_C000, 0xE282_2001, 0xE251_1001, 0x1AFF_FFF7, 0xE12F_FF1E];
        let program = Program {
            text: Segment { base: BASE, bytes: words.iter().flat_map(|w| w.to_le_bytes()).collect() },
            seeds: vec![(BASE, Source::Entry)],
            slots: None,
        };
        let library = library_reaching("tables", &program, Memory::PageTables);
        assert_eq!(library.memory(), Memory::PageTables);

        let mut state = vec![0u8; 0x1000];
        PAGE.store(state.as_mut_ptr(), Ordering::Relaxed);
        let seed = 0x208A_ED6Au32;
        state[..4].copy_from_slice(&seed.to_le_bytes());
        let mut reads = vec![std::ptr::null_mut::<u8>(); 1 << 20];
        reads[(STATE >> 12) as usize] = state.as_mut_ptr();
        let writes = vec![std::ptr::null_mut::<u8>(); 1 << 20];

        let (mut vfp, mut fpscr) = ([0u32; 32], 0u32);
        let mut ctx = Context {
            r: [0; 16],
            n: 0,
            z: 0,
            c: 0,
            v: 0,
            q: 0,
            thumb: 0,
            ge: 0,
            exclusive: 0,
            budget: i32::MAX,
            exit: EXIT_NONE,
            svc: 0,
            depth: 0,
            exclusive_address: 0,
            tls: 0,
            read_view: reads.as_ptr() as *mut u8,
            write_view: writes.as_ptr() as *mut u8,
            vfp: vfp.as_mut_ptr(),
            fpscr: &mut fpscr,
            host: &HOST,
            user: &library as *const Library as *mut std::ffi::c_void,
            stack_limit: recomp_abi::stack_limit(),
            tick_end: 0,
            tick_last: 0,
            tick_floor: i32::MAX,
            tick_cost: 0,
            tick_at: recomp_abi::NO_TICKS,
            ticks: 0,
            wait_at: recomp_abi::NO_TICKS,
            release_at: recomp_abi::NO_TICKS,
            held: 0,
            holding: 0,
            held_floor: recomp_abi::NOTHING_HELD,
            done: 0,
            trail: [0; recomp_abi::TRAIL],
        };
        const DONE: u32 = 0x0020_0000;
        (ctx.r[0], ctx.r[1], ctx.r[5], ctx.r[14], ctx.r[15]) = (STATE, LENGTH as u32 - 1, MULTIPLIER, DONE, BASE);
        let code = library.lookup(BASE).expect("code for the loop");
        // SAFETY: the code came from the library, and the context has what
        // it needs
        let back = unsafe { code(&mut ctx) };
        assert_eq!((ctx.exit, back), (EXIT_NONE, DONE));
        assert_eq!(WRITES.load(Ordering::Relaxed), LENGTH as u32 - 1);

        let mut want = vec![seed];
        for i in 1..LENGTH as u32 {
            let last = want[want.len() - 1];
            want.push(MULTIPLIER.wrapping_mul(last ^ (last >> 30)).wrapping_add(i));
        }
        let got: Vec<u32> = state.chunks(4).take(LENGTH).map(|word| u32::from_le_bytes(word.try_into().unwrap())).collect();
        assert_eq!(got, want);
    }

    /// the code for program, built and loaded, in a folder named after test
    /// while it builds.
    #[cfg(feature = "host")]
    fn library(test: &str, program: &Program) -> recomp_abi::Library {
        library_reaching(test, program, recomp_abi::Memory::Views)
    }

    /// library, with the code compiled to reach memory as memory says.
    #[cfg(feature = "host")]
    fn library_reaching(test: &str, program: &Program, memory: recomp_abi::Memory) -> recomp_abi::Library {
        let analysis = discover::analyze(program);
        let units = [Unit { module: None, program, analysis: &analysis }];
        let files = generate(&units, &[]);
        let dir = std::env::temp_dir().join(format!("3dsrecomp-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, text) in &files {
            std::fs::write(dir.join(name), text).unwrap();
        }
        let sources: Vec<String> = files.iter().map(|(name, _)| name.clone()).filter(|name| name.ends_with(".c")).collect();
        let path = dir.join(recomp_abi::library_name(1));
        let mut compiler = crate::compile::check(None).expect("a C compiler");
        compiler.leading.extend(memory.compiler_flags().iter().map(|flag| flag.to_string()));
        crate::compile::compile(&compiler, &dir, &sources, &path, &|_, _, _| true, false).unwrap();
        let library = recomp_abi::Library::open(&path).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        library
    }

    /// GetSystemTick run for real: the code answers it itself at the one
    /// place the host lets it, while the budget is above the floor, and the
    /// host answers the rest.
    #[cfg(feature = "host")]
    #[test]
    fn the_code_reads_the_clock_where_the_host_lets_it() {
        use recomp_abi::{Code, Context, Host, Library, EXIT_NONE};
        use std::sync::atomic::{AtomicU32, Ordering};

        static ASKED: AtomicU32 = AtomicU32::new(0);
        unsafe extern "C" fn interpret(_: *mut Context, _: u32, _: u32) {}
        // the host's tick, which the code's never is
        unsafe extern "C" fn svc(ctx: *mut Context, number: u32) {
            assert_eq!(number, 0x28);
            ASKED.fetch_add(1, Ordering::Relaxed);
            (*ctx).r[0] = 7;
            (*ctx).r[1] = 0;
        }
        unsafe extern "C" fn lookup(ctx: *mut Context, address: u32) -> Option<Code> {
            (*((*ctx).user as *const Library)).lookup(address)
        }
        static HOST: Host = Host::for_views(interpret, lookup, svc);

        // svc 0x28, mov r2, r0, svc 0x28, bx lr
        let words = [0xEF00_0028u32, 0xE1A0_2000, 0xEF00_0028, 0xE12F_FF1E];
        let program = Program {
            text: Segment { base: BASE, bytes: words.iter().flat_map(|w| w.to_le_bytes()).collect() },
            seeds: vec![(BASE, Source::Entry)],
            slots: None,
        };
        let library = library("ticks", &program);
        let (mut vfp, mut fpscr) = ([0u32; 32], 0u32);
        let mut ctx = Context {
            r: [0; 16],
            n: 0,
            z: 0,
            c: 0,
            v: 0,
            q: 0,
            thumb: 0,
            ge: 0,
            exclusive: 0,
            budget: 0,
            exit: 0,
            svc: 0,
            depth: 0,
            exclusive_address: 0,
            tls: 0,
            // the code reaches no memory
            read_view: std::ptr::null_mut(),
            write_view: std::ptr::null_mut(),
            vfp: vfp.as_mut_ptr(),
            fpscr: &mut fpscr,
            host: &HOST,
            user: &library as *const Library as *mut std::ffi::c_void,
            stack_limit: 0,
            tick_end: 1000,
            tick_last: 0,
            tick_floor: 10,
            tick_cost: 150,
            tick_at: BASE + 4,
            ticks: 0,
            wait_at: recomp_abi::NO_TICKS,
            release_at: recomp_abi::NO_TICKS,
            held: 0,
            holding: 0,
            held_floor: recomp_abi::NOTHING_HELD,
            done: 0,
            trail: [0; recomp_abi::TRAIL],
        };
        let run = |ctx: &mut Context, floor: i32| {
            ASKED.store(0, Ordering::Relaxed);
            (ctx.r[14], ctx.r[15], ctx.budget, ctx.ticks, ctx.tick_floor) = (0x0020_0000, BASE, 500, 0, floor);
            ctx.exit = EXIT_NONE;
            ctx.stack_limit = recomp_abi::stack_limit();
            let code = library.lookup(BASE).expect("code for the program");
            // SAFETY: the code came from the library, and the context has
            // what it needs
            let back = unsafe { code(ctx) };
            assert_eq!((back, ctx.exit), (0x0020_0000, EXIT_NONE));
            ASKED.load(Ordering::Relaxed)
        };

        // the first is the code's, the clock less the budget, the second the
        // host's, the address after it not the one the host named
        assert_eq!(run(&mut ctx, 10), 1);
        assert_eq!((ctx.r[0], ctx.ticks), (7, 1));
        assert_eq!(ctx.r[2] as u64, ctx.tick_last);
        assert!((1000 - 500..=1000 - 496).contains(&ctx.tick_last), "{}", ctx.tick_last);
        assert_eq!(ctx.budget, 500 - 4 - 150, "four instructions and a tick");

        // with the budget at or below the floor the host answers both
        assert_eq!(run(&mut ctx, 500), 2);
        assert_eq!((ctx.r[0], ctx.r[2], ctx.ticks, ctx.budget), (7, 7, 0, 500 - 4));
    }

    /// WaitSynchronizationN and ReleaseMutex run for real: the code takes
    /// and lets go of the mutex the host lent it itself, at the places the
    /// host lets it, while the budget is above the floor, leaving each in
    /// the trail with the ticks, and the host answers the rest.
    #[cfg(feature = "host")]
    #[test]
    fn the_code_takes_the_mutex_the_host_lends_it() {
        use recomp_abi::{Code, Context, Host, Library, EXIT_NONE, TRAIL};
        use std::sync::Mutex;

        static ASKED: Mutex<Vec<u32>> = Mutex::new(Vec::new());
        unsafe extern "C" fn interpret(_: *mut Context, _: u32, _: u32) {}
        unsafe extern "C" fn svc(ctx: *mut Context, number: u32) {
            ASKED.lock().unwrap().push(number);
            let r = &mut (*ctx).r;
            match number {
                0x25 => (r[0], r[1]) = (0, 0),
                0x14 => r[0] = 0,
                _ => (r[0], r[1]) = (7, 0),
            }
        }
        unsafe extern "C" fn lookup(ctx: *mut Context, address: u32) -> Option<Code> {
            (*((*ctx).user as *const Library)).lookup(address)
        }
        static HOST: Host = Host::for_views(interpret, lookup, svc);

        // svc 0x25, mov r0, r5, svc 0x14, svc 0x28, bx lr
        let words = [0xEF00_0025u32, 0xE1A0_0005, 0xEF00_0014, 0xEF00_0028, 0xE12F_FF1E];
        let program = Program {
            text: Segment { base: BASE, bytes: words.iter().flat_map(|w| w.to_le_bytes()).collect() },
            seeds: vec![(BASE, Source::Entry)],
            slots: None,
        };
        let library = library("mutex", &program);
        // where the handles are, a page the code reaches, its last word,
        // and a page of zeros after it
        const HANDLES: u32 = 0x0810_0000;
        const HELD: u32 = 0x0001_0012;
        let (shared, view) = memory_at(HANDLES, 0x2000);
        // SAFETY: the first page of the memory just made
        let page = unsafe { std::slice::from_raw_parts_mut(shared.as_ptr(), 0x1000) };
        page[..4].copy_from_slice(&HELD.to_le_bytes());
        page[0xFFC..].copy_from_slice(&HELD.to_le_bytes());
        page[8..12].copy_from_slice(&0x0001_0013u32.to_le_bytes());
        let (mut vfp, mut fpscr) = ([0u32; 32], 0u32);
        let mut ctx = Context {
            r: [0; 16],
            n: 0,
            z: 0,
            c: 0,
            v: 0,
            q: 0,
            thumb: 0,
            ge: 0,
            exclusive: 0,
            budget: 0,
            exit: 0,
            svc: 0,
            depth: 0,
            exclusive_address: 0,
            tls: 0,
            read_view: view.base(),
            write_view: view.base(),
            vfp: vfp.as_mut_ptr(),
            fpscr: &mut fpscr,
            host: &HOST,
            user: &library as *const Library as *mut std::ffi::c_void,
            stack_limit: 0,
            tick_end: 1000,
            tick_last: 0,
            tick_floor: 10,
            tick_cost: 150,
            tick_at: BASE + 0x10,
            ticks: 0,
            wait_at: BASE + 4,
            release_at: BASE + 0xC,
            held: HELD,
            holding: 0,
            held_floor: 10,
            done: 0,
            trail: [0; TRAIL],
        };
        // runs the program from the top with the handles at handles, how
        // many there are in count, the handle let go of in r5, and floor
        let run = |ctx: &mut Context, handles: u32, count: u32, floor: i32| {
            ASKED.lock().unwrap().clear();
            (ctx.r[14], ctx.r[15], ctx.budget, ctx.ticks) = (0x0020_0000, BASE, 500, 0);
            (ctx.r[1], ctx.r[2], ctx.r[5], ctx.held_floor) = (handles, count, HELD, floor);
            ctx.exit = EXIT_NONE;
            ctx.stack_limit = recomp_abi::stack_limit();
            let code = library.lookup(BASE).expect("code for the program");
            // SAFETY: the code came from the library, and the context has
            // what it needs
            let back = unsafe { code(ctx) };
            assert_eq!((back, ctx.exit), (0x0020_0000, EXIT_NONE));
            std::mem::take(&mut *ASKED.lock().unwrap())
        };

        // the code takes it, lets it go and reads the clock, all itself
        ctx.done = 0;
        assert_eq!(run(&mut ctx, HANDLES, 1, 10), []);
        assert_eq!((ctx.holding, ctx.done, ctx.ticks, ctx.r[0], ctx.r[1]), (0, 3, 1, ctx.tick_last as u32, 0));
        assert!((1000 - 500..=1000 - 495).contains(&ctx.tick_last), "{}", ctx.tick_last);
        assert_eq!(ctx.trail[..3], [BASE + 4, BASE + 0xC, BASE + 0x10]);
        assert_eq!(ctx.budget, 500 - 5 - 150, "five instructions and a tick");
        // the last word of a page, held once already
        (ctx.holding, ctx.done) = (1, 0);
        assert_eq!(run(&mut ctx, HANDLES + 0xFFC, 1, 10), []);
        assert_eq!((ctx.holding, ctx.done), (1, 3));
        // the trail goes round
        (ctx.holding, ctx.done) = (0, TRAIL as u32 - 1);
        assert_eq!(run(&mut ctx, HANDLES, 1, 10), []);
        assert_eq!((ctx.done, ctx.trail[TRAIL - 1], ctx.trail[0], ctx.trail[1]), (TRAIL as u32 + 2, BASE + 4, BASE + 0xC, BASE + 0x10));
        ctx.done = 0;

        // the host answers another handle, two of them, one half on the
        // next page or one on it, and a release of a mutex the thread does
        // not hold
        assert_eq!(run(&mut ctx, HANDLES + 8, 1, 10), [0x25, 0x14]);
        assert_eq!(run(&mut ctx, HANDLES, 2, 10), [0x25, 0x14]);
        assert_eq!(run(&mut ctx, HANDLES + 0xFFE, 1, 10), [0x25, 0x14]);
        assert_eq!(run(&mut ctx, HANDLES + 0x1000, 1, 10), [0x25, 0x14]);
        // only the ticks went in the trail
        assert_eq!((ctx.holding, ctx.done, ctx.ticks), (0, 4, 1));
        assert_eq!(ctx.trail[..4], [BASE + 0x10; 4]);
        // and the waits and releases at or below the floor, not the tick
        ctx.done = 0;
        assert_eq!(run(&mut ctx, HANDLES, 1, 500), [0x25, 0x14]);
        assert_eq!((ctx.holding, ctx.done, ctx.ticks), (0, 1, 1));
    }

    /// size bytes of zeros, readable and writable at address in a view, for
    /// code run in a test.
    #[cfg(feature = "host")]
    fn memory_at(address: u32, size: usize) -> (recomp_abi::view::Shared, recomp_abi::view::View) {
        use recomp_abi::view::{Access, Shared, View};
        let shared = Shared::new(size).expect("memory for the guest");
        let mut view = View::new().expect("a view");
        view.map(address as usize, &shared, 0, size, Access::ReadWrite).expect("the guest's memory in the view");
        (shared, view)
    }

    /// compiles sources among files, in a folder of their own named after
    /// test, panicking with the compiler's complaint when they do not.
    fn compiles(test: &str, files: &BTreeMap<String, String>, sources: &[&str]) {
        let dir = std::env::temp_dir().join(format!("3dsrecomp-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, text) in files {
            std::fs::write(dir.join(name), text).unwrap();
        }
        let sources: Vec<String> = sources.iter().map(|s| s.to_string()).collect();
        let compiler = crate::compile::check(None).expect("a C compiler");
        let built = crate::compile::objects(&compiler, &dir, &sources, &|_, _, _| true, false);
        std::fs::remove_dir_all(&dir).ok();
        built.unwrap();
    }

    /// every function starts by checking its stale flag, and the tables say
    /// what it was made from, a span for each run of its instructions and
    /// the hash of their bytes.
    #[test]
    fn functions_say_what_they_were_made_from() {
        // bl BASE + 8, bx lr, then the callee, bx lr
        let files = generated(&[]);
        let code = &files["code000.c"];
        assert!(code.contains("if (LIKELY(target == recomp_starts[0])) goto L_00100000;\n    STALE_CHECK_AT(recomp_stale[0], target)"));
        assert!(code.contains("STALE_CHECK_AT(recomp_stale[1], target)"));
        assert!(files["entries.c"].contains("uint32_t recomp_starts[2] = {0x00100000u, 0x00100008u};"));
        let tables = &files["entries.c"];
        let mut caller = recomp_abi::CodeHash::default();
        caller.add(&[0x00, 0x00, 0x00, 0xEB, 0x1E, 0xFF, 0x2F, 0xE1]);
        assert!(tables.contains(&format!("{{0x00100000u, 0x00100008u, 0x{:016X}ull}},", caller.value())), "{tables}");
        assert!(tables.contains("{0x00100008u, 0x0010000Cu, 0x"));
        // a function each, a run of one piece each
        assert!(tables.contains("static const Run origin_runs[] = {\n    {0, 1},\n    {1, 2},\n};"), "{tables}");
        assert!(tables.contains("RECOMP_EXPORT const Origins recomp_origins[] = {\n    {2, 2, origin_pieces, origin_functions, origin_runs, origin_owners, recomp_stale, recomp_starts},"));

        compiles("origins", &files, &["code000.c", "entries.c"]);
    }

    /// code several functions hold is cut where any of them starts or ends,
    /// and each function's code is whole pieces.
    #[test]
    fn overlapping_code_is_cut_into_pieces() {
        let pieces = pieces([(0x100, 0x120), (0x110, 0x118), (0x118, 0x130), (0x200, 0x204)].into_iter());
        assert_eq!(pieces, [(0x100, 0x110), (0x110, 0x118), (0x118, 0x120), (0x120, 0x130), (0x200, 0x204)]);
    }

    /// a file holding functions of the executable and of a module declares
    /// what both use.
    #[test]
    fn units_that_share_a_file_compile() {
        let program = Program {
            text: Segment { base: BASE, bytes: [0xEB00_0000u32, 0xE12F_FF1E, 0xE12F_FF1E].iter().flat_map(|w| w.to_le_bytes()).collect() },
            seeds: vec![(BASE, Source::Entry)],
            slots: None,
        };
        let analysis = discover::analyze(&program);
        let units = [
            Unit { module: None, program: &program, analysis: &analysis },
            Unit { module: Some("First"), program: &program, analysis: &analysis },
            Unit { module: Some("Second"), program: &program, analysis: &analysis },
        ];
        let files: BTreeMap<String, String> = generate(&units, &[]).into_iter().collect();
        let code = &files["code000.c"];
        assert!(code.contains("#include \"m001_functions.h\"") && code.contains("#include \"m002_functions.h\""));
        assert!(code.contains("STALE_CHECK_AT(m002_recomp_stale[1], target)"));
        assert!(code.contains("if (LIKELY(target == (module_base + m002_recomp_starts[1])))"));
        assert!(files["entries.c"].contains("{2, 2, m002_origin_pieces, m002_origin_functions, m002_origin_runs, m002_origin_owners, m002_recomp_stale, m002_recomp_starts},"));

        compiles("units", &files, &["code000.c", "entries.c"]);
    }

    #[test]
    fn overrides_written_as_the_docs_show_compile() {
        let replaced = Override {
            module: None,
            address: BASE + 8,
            name: "override_0x00100008".to_owned(),
            original: "original_0x00100008".to_owned(),
        };
        let mut files = generated(std::slice::from_ref(&replaced));
        files.insert(
            "override.c".to_owned(),
            r#"#include "overrides.h"

RECOMP_OVERRIDE(0x00100008) {
    uint32_t start = ctx->r[0], end = start;
    BUDGET(0x00100008u, 4);
    while (mem_read8(ctx, end))
        end++;
    mem_write32(ctx, ctx->r[1], mem_read32(ctx, ctx->r[2]));
    vfp_set_s(ctx, 0, vfp_s(ctx, 1) * 2.0f);
    vfp_set_d(ctx, 1, vfp_d(ctx, 2) + 1.0);
    vfp_compare(ctx, vfp_d(ctx, 1), 0.0);
    ctx->r[0] = end - start;
    if (ctx->r[0] == 0) {
        TAIL_CALL(RECOMP_ORIGINAL(0x00100008));
    }
    if (ctx->r[0] == 1) {
        CALL(RECOMP_ORIGINAL(0x00100008));
        ctx->r[0] += 1;
    }
    RETURN_TO(ctx->r[14]);
}
"#
            .to_owned(),
        );
        compiles("overrides", &files, &["code000.c", "override.c"]);
    }

    #[test]
    fn overrides_take_the_place_of_what_they_replace() {
        let replaced = Override {
            module: None,
            address: BASE + 8,
            name: "override_0x00100008".to_owned(),
            original: "original_0x00100008".to_owned(),
        };
        let files = generated(std::slice::from_ref(&replaced));
        let code = &files["code000.c"];
        assert!(code.contains("CALL_RETURNING(override_0x00100008, 0x00100004u);"));
        assert!(files["functions.h"].contains("uint32_t override_0x00100008(Context *ctx);"));
        assert!(files["entries.c"].contains("{0x00100008u, override_0x00100008},"));
        assert!(files["entries.c"].contains(&format!("recomp_generation = {}u;", recomp_abi::GENERATION)));
        let header = &files["overrides.h"];
        assert!(header.contains("static inline uint32_t original_0x00100008(Context *ctx) {"));
        assert!(header.contains("return f_00100008(ctx);"));

        // without overrides direct calls pass target directly
        let plain = generated(&[]);
        assert!(plain["code000.c"].contains("CALL_DIRECT(f_00100008_d, 0x00100008u, 0x00100004u);"));
        assert!(!plain.contains_key("overrides.h"));
    }
}
