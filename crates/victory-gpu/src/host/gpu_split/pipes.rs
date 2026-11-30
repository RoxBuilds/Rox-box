//! The title's dispatches by pipeline (`VICTORY_GPU_SPLIT`, `pipelines`, on by
//! default): the card's time and the dispatches of each compute pipeline, the
//! log's table of the costliest once a second and over the steady state at the
//! end, and for the run report only figures that name nothing (how many
//! pipelines ran, the time of the costliest 1, 5 and 20).
//!
//! How. With pipelines on, a run of the title's dispatches begins where the
//! pipeline changes as well as where the kind does ([`super::Marks::mark_dispatch`]),
//! so each run is of one pipeline, and it counts what its dispatches asked
//! for (direct ones and their groups, indirect ones). When a submission lands
//! ([`fold`]) each run's time goes to its pipeline as well as to its kind.
//! Late in a frame's budget a change of pipeline alone is not cut: such a run
//! is of pipelines not told apart ([`MIXED`]); the time by kind stays exact.
//!
//! Which programs have loops ([`Loops`]): from the console program's code,
//! looked at once per pipeline by the thread that puts the table together
//! (one of its own, `VICTORY_PIPE_TABLE_ASIDE`; else the line's, at most 20 ms
//! of it a second), the costliest first, never while recording:
//! a backward branch is a loop (the translator caps every compute loop at its
//! loop limit, 4,096 iterations by default), told apart by
//! [`victory_shader::loops`]: a poll of memory reads at an address the loop
//! does not change and leaves on what it read, so its time is waiting for
//! something else to change that memory; a gather reads memory at addresses
//! that move with the loop (a filter over neighbours, a walk of a list) and
//! stores none, so its time is the reads' own, slower the farther the memory
//! (the card's memory moved to the PC's when over its budget). Before, every
//! loop that read and stored nothing was called a poll: filter kernels were
//! taken for waits.
//!
//! The title's own ray tracing ([`RayRole`]): each pipeline of the table that
//! is the structure builder's says so (`structure builder`), and so does one
//! whose program tests structure nodes (`walks structures`); the line ends
//! with the time and dispatches of each of the two, over every pipeline that
//! ran, not only the costliest. That is the A/B of `VICTORY_RAY_TRACING`
//! measured: what the builder costs a frame, and what the programs that walk
//! the structures cost with them built.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::Mark;
use crate::pipeline::{RayRole, Shader};
use crate::pipeline::host::HostPipeline;

/// A pipeline of the title's dispatches: its place in the table.
pub(crate) type Pipe = u32;
/// Not of one of the title's dispatches.
pub(crate) const NO_PIPE: Pipe = u32::MAX;
/// Of the title's dispatches of pipelines not told apart (a change of
/// pipeline alone late in the frame's budget, or a table that is full).
pub(crate) const MIXED: Pipe = u32::MAX - 1;
/// The most pipelines the table keeps apart.
const MOST: usize = 1 << 16;
/// Pipelines a second kept for the steady state's table (the rest summed).
const KEPT_A_SECOND: usize = 64;
/// Seconds kept for it.
const SECONDS_KEPT: usize = 7200;
/// Pipelines in a line.
const TOP: usize = 20;

/// What the dispatches of a run asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Asked {
    pub(crate) direct: u32,
    pub(crate) indirect: u32,
    /// The groups of the direct ones.
    pub(crate) groups: u64,
}

impl Asked {
    /// One more dispatch, of `groups` groups (`None`: indirect).
    pub(crate) fn add(&mut self, groups: Option<u64>) {
        match groups {
            Some(g) => {
                self.direct = self.direct.saturating_add(1);
                self.groups = self.groups.saturating_add(g);
            }
            None => self.indirect = self.indirect.saturating_add(1),
        }
    }
}

/// What a compute program's loops are, by its console code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Loops {
    /// The code could not be looked at.
    Unknown,
    None,
    /// A loop (capped by the translator's loop limit).
    Loop,
    /// A loop that reads memory at addresses it moves and stores none.
    Reads,
    /// A loop that waits on memory something else changes.
    Poll,
}

impl Loops {
    fn word(self) -> &'static str {
        match self {
            Loops::Unknown => "loops not known (yet)",
            Loops::None => "no loop",
            Loops::Loop => "a loop",
            Loops::Reads => "a loop that reads memory (a gather: it waits on no one)",
            Loops::Poll => "a loop shaped as a poll of memory",
        }
    }
}

/// A pipeline of the table.
struct Info {
    /// Its shaders as the runtime logs them (`[compute <hash>]`).
    name: String,
    wave64: bool,
    /// Its part in the title's ray tracing.
    ray_role: RayRole,
    /// Threads a group.
    threads: u64,
    shader: Option<Arc<Shader>>,
    loops: OnceLock<Loops>,
    /// Its compute program's dword in the buffer of cut loops ([`cuts`]).
    cut_slot: OnceLock<Option<u32>>,
}

impl Info {
    /// Its loops, looked at now if `until` has not passed (the line's time
    /// for it: the line runs on the thread that counts frames); else not
    /// known yet.
    fn loops(&self, until: std::time::Instant) -> Loops {
        if let Some(&known) = self.loops.get() {
            return known;
        }
        if std::time::Instant::now() >= until {
            return Loops::Unknown;
        }
        *self.loops.get_or_init(|| self.shader.as_deref().map_or(Loops::Unknown, loops_of))
    }
}

/// The time a line may spend looking at programs' loops it has not seen.
const LOOK_BUDGET: std::time::Duration = std::time::Duration::from_millis(20);

#[derive(Default)]
struct Table {
    /// By the host pipeline object's address.
    by_key: HashMap<usize, Pipe>,
    infos: Vec<Arc<Info>>,
}

static TABLE: Mutex<Option<Table>> = Mutex::new(None);

/// The pipeline of host pipeline `p` (at `key`, its object's address), put
/// in the table at its first dispatch. (An address used again by another
/// pipeline gets a place of its own: the name differs.)
pub(super) fn pipe(key: usize, p: &HostPipeline) -> Pipe {
    let mut table = TABLE.lock().unwrap_or_else(|e| e.into_inner());
    let table = table.get_or_insert_with(Table::default);
    if let Some(&at) = table.by_key.get(&key)
        && table.infos.get(at as usize).is_some_and(|i| i.name == p.name)
    {
        return at;
    }
    if table.infos.len() >= MOST {
        return MIXED;
    }
    let stage = p.stages.first();
    let translated = stage.map(|s| s.translated());
    let info = Info {
        name: p.name.clone(),
        wave64: translated.is_some_and(|t| t.wave64),
        ray_role: translated.map_or(RayRole::None, |t| t.ray_role),
        threads: translated.and_then(|t| t.threads).map_or(0, |t| t.iter().map(|&n| u64::from(n)).product()),
        shader: stage.map(|s| s.shader.clone()),
        loops: OnceLock::new(),
        cut_slot: OnceLock::new(),
    };
    let at = table.infos.len() as Pipe;
    table.infos.push(Arc::new(info));
    table.by_key.insert(key, at);
    at
}

fn info(pipe: Pipe) -> Option<Arc<Info>> {
    TABLE.lock().unwrap_or_else(|e| e.into_inner()).as_ref()?.infos.get(pipe as usize).cloned()
}

/// A pipeline's card time (ns) and dispatches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Sum {
    ns: u64,
    direct: u64,
    indirect: u64,
    groups: u64,
}

impl Sum {
    fn add(&mut self, other: &Sum) {
        self.ns += other.ns;
        self.direct += other.direct;
        self.indirect += other.indirect;
        self.groups += other.groups;
    }
}

/// Since the last line.
static SECOND: Mutex<Option<HashMap<Pipe, Sum>>> = Mutex::new(None);

/// A landed submission's runs ([`super::Pending::fold`]): the time between
/// each timestamp and the next goes to the pipeline of the run it begins (a
/// timestamp not written or out of order gives that run no time, as for the
/// kinds), with what its dispatches asked for.
pub(super) fn fold(ticks: &[u64], marks: &[Mark], frequency: u64) {
    let longest = frequency.saturating_mul(10);
    let mut second = SECOND.lock().unwrap_or_else(|e| e.into_inner());
    let second = second.get_or_insert_with(HashMap::new);
    for (pair, mark) in ticks.windows(2).zip(marks) {
        if mark.pipe == NO_PIPE {
            continue;
        }
        let (a, b) = (pair[0], pair[1]);
        let ticks = if a == 0 || b == 0 || b < a || b - a > longest { 0 } else { b - a };
        let sum = second.entry(mark.pipe).or_default();
        sum.ns += (u128::from(ticks) * 1_000_000_000 / u128::from(frequency.max(1))) as u64;
        sum.direct += u64::from(mark.dispatches.direct);
        sum.indirect += u64::from(mark.dispatches.indirect);
        sum.groups += mark.dispatches.groups;
    }
}

/// A second of the line: its frames and its pipelines, the costliest first
/// (at most [`KEPT_A_SECOND`]), and the rest summed.
struct Kept {
    frames: f64,
    measured_ns: u64,
    top: Vec<(Pipe, Sum)>,
    /// The structure builder's and the walking programs' sums, of every
    /// pipeline of the second ([`role_sums`]).
    roles: [Sum; 2],
}

static SECONDS: Mutex<Vec<Kept>> = Mutex::new(Vec::new());

/// The pipelines of a second, the costliest first; [`MIXED`] apart.
fn ranked(sums: HashMap<Pipe, Sum>) -> (Vec<(Pipe, Sum)>, Sum) {
    let mut mixed = Sum::default();
    let mut all: Vec<(Pipe, Sum)> = sums
        .into_iter()
        .filter(|(pipe, sum)| {
            if *pipe == MIXED {
                mixed.add(sum);
            }
            *pipe != MIXED
        })
        .collect();
    all.sort_by(|a, b| b.1.ns.cmp(&a.1.ns).then(a.0.cmp(&b.0)));
    (all, mixed)
}

/// The report's figures of a second's pipelines: how many ran, and the card
/// time (ns) of the costliest 1, 5 and 20 of them.
fn figures(ranked: &[(Pipe, Sum)]) -> [u64; 4] {
    let top = |n: usize| ranked.iter().take(n).map(|(_, s)| s.ns).sum::<u64>();
    [ranked.len() as u64, top(1), top(5), top(TOP)]
}

/// The line's second of `frames` frames, whose card time measured was
/// `measured_ns`: what the report takes ([`figures`]), kept for the steady
/// state, and with `log` the table in the log.
pub(super) fn second(frames: f64, measured_ns: u64, log: bool) -> [u64; 4] {
    cuts::second();
    let sums = SECOND.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    if sums.is_empty() {
        return [0; 4];
    }
    let (ranked, mixed) = ranked(sums);
    let out = figures(&ranked);
    if log && frames > 0.0 && !(table_aside() && aside::give(frames, measured_ns, ranked.clone(), mixed)) {
        let until = std::time::Instant::now() + LOOK_BUDGET;
        tracing::info!("{}", table_line("a second", frames, measured_ns, &ranked, &mixed, None, until));
    }
    // (Of every pipeline, before the cut: most of the builder's are small.)
    let roles = role_sums(&ranked);
    let mut top = ranked;
    let mut rest = mixed;
    for (_, s) in top.iter().skip(KEPT_A_SECOND) {
        rest.add(s);
    }
    top.truncate(KEPT_A_SECOND);
    top.push((MIXED, rest));
    let mut seconds = SECONDS.lock().unwrap_or_else(|e| e.into_inner());
    if seconds.len() < SECONDS_KEPT {
        seconds.push(Kept { frames, measured_ns, top, roles });
    }
    out
}

/// Whether the log's table of each second is put together on a thread of its
/// own (`VICTORY_PIPE_TABLE_ASIDE`, on unless `0`; `0`: by the frame line, as
/// before).
///
/// The table looks at the console code of the pipelines whose loops are not
/// known yet (once each: [`Info::loops`]). By the frame line that was up to
/// [`LOOK_BUDGET`] of the submitting thread once a second, right after a
/// present, for as long as new pipelines came: a profile had it at 3 ms a
/// frame of that thread, minutes into a run. Aside the thread has no budget
/// but [`ASIDE_BUDGET`] a table, and the frame line only hands it the second's
/// figures. What changes: the table is said a little later, by another
/// thread, and names fewer programs "not known (yet)". The report's figures
/// ([`figures`]) are the frame line's, as before.
fn table_aside() -> bool {
    crate::toggled!("VICTORY_PIPE_TABLE_ASIDE")
}

/// The time the thread aside may spend looking at loops for one table (it is
/// behind nothing, but tables queue behind it).
const ASIDE_BUDGET: std::time::Duration = std::time::Duration::from_millis(250);

/// The tables' thread ([`table_aside`]).
mod aside {
    use super::{ASIDE_BUDGET, Pipe, Sum, table_line};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock, mpsc};

    type Table = (f64, u64, Vec<(Pipe, Sum)>, Sum);

    /// Microseconds the thread spent on tables since [`taken_us`] was last
    /// asked.
    static SPENT_US: AtomicU64 = AtomicU64::new(0);

    /// Hands a second's table to the thread; `false` if there is none (it
    /// could not be made), and the caller says it.
    pub(super) fn give(frames: f64, measured_ns: u64, ranked: Vec<(Pipe, Sum)>, mixed: Sum) -> bool {
        static THREAD: OnceLock<Option<Mutex<mpsc::Sender<Table>>>> = OnceLock::new();
        let thread = THREAD.get_or_init(|| {
            let (send, tables) = mpsc::channel::<Table>();
            std::thread::Builder::new()
                .name("victory-pipe-table".into())
                .spawn(move || {
                    for table in tables {
                        let began = std::time::Instant::now();
                        let line = line_of(&table);
                        tracing::info!("{line}");
                        SPENT_US.fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
                    }
                })
                .ok()
                .map(|_| Mutex::new(send))
        });
        thread
            .as_ref()
            .is_some_and(|send| send.lock().unwrap_or_else(|e| e.into_inner()).send((frames, measured_ns, ranked, mixed)).is_ok())
    }

    /// What the thread says of a table.
    pub(super) fn line_of((frames, measured_ns, ranked, mixed): &Table) -> String {
        table_line("a second", *frames, *measured_ns, ranked, mixed, None, std::time::Instant::now() + ASIDE_BUDGET)
    }

    /// [`SPENT_US`], taken.
    pub(super) fn taken_us() -> u64 {
        SPENT_US.swap(0, Ordering::Relaxed)
    }
}

/// Microseconds the tables' thread spent since the last call: work the
/// submitting thread did before (`VICTORY_PIPE_TABLE_ASIDE`).
pub(super) fn aside_us() -> u64 {
    aside::taken_us()
}

/// The time and dispatches of the structure builder's pipelines and of
/// those that walk structures, of `ranked` ([`RayRole`]).
fn role_sums(ranked: &[(Pipe, Sum)]) -> [Sum; 2] {
    let table = TABLE.lock().unwrap_or_else(|e| e.into_inner());
    let mut sums = [Sum::default(); 2];
    for (pipe, sum) in ranked {
        match table.as_ref().and_then(|t| t.infos.get(*pipe as usize)).map(|i| i.ray_role) {
            Some(RayRole::Builder) => sums[0].add(sum),
            Some(RayRole::Walks) => sums[1].add(sum),
            _ => {}
        }
    }
    sums
}

impl RayRole {
    /// As the log's table says it of a pipeline.
    fn word(self) -> &'static str {
        match self {
            RayRole::None => "",
            RayRole::Builder => ", structure builder",
            RayRole::Walks => ", walks structures",
        }
    }
}

/// The log's table: the costliest [`TOP`] of `ranked` per frame, the
/// dispatches of programs with loops, and the title's ray tracing (`roles`,
/// summed over more than `ranked` holds; `None`: over `ranked`); loops not
/// known yet are looked at until `until`.
fn table_line(
    over: &str,
    frames: f64,
    measured_ns: u64,
    ranked: &[(Pipe, Sum)],
    mixed: &Sum,
    roles: Option<[Sum; 2]>,
    until: std::time::Instant,
) -> String {
    let per = |v: u64| v as f64 / frames.max(1e-9);
    let ms = |ns: u64| per(ns) / 1e6;
    let share = |ns: u64| 100.0 * ns as f64 / measured_ns.max(1) as f64;
    let mut text = format!(
        "the card's time per frame by compute pipeline (VICTORY_GPU_SPLIT pipelines; {over}, {frames:.0} frames, \
         {:.2} ms measured): the costliest {} of {} that ran:",
        ms(measured_ns),
        ranked.len().min(TOP),
        ranked.len()
    );
    let (mut looped, mut gathers, mut polled, mut unknown) = (Sum::default(), Sum::default(), Sum::default(), Sum::default());
    let [builder, walks] = roles.unwrap_or_else(|| role_sums(ranked));
    for (i, (pipe, sum)) in ranked.iter().enumerate() {
        let info = info(*pipe);
        let role = info.as_ref().map_or(RayRole::None, |i| i.ray_role);
        let loops = info.as_ref().map_or(Loops::Unknown, |i| i.loops(until));
        match loops {
            Loops::Loop => looped.add(sum),
            Loops::Reads => {
                looped.add(sum);
                gathers.add(sum);
            }
            Loops::Poll => {
                looped.add(sum);
                polled.add(sum);
            }
            Loops::Unknown => unknown.add(sum),
            Loops::None => {}
        }
        if i >= TOP {
            continue;
        }
        let (name, wave64, threads) =
            info.as_ref().map_or(("?", false, 0), |i| (i.name.as_str(), i.wave64, i.threads));
        text.push_str(&format!(
            " {}. {name} {:.2} ms {:.1}%, {:.1} dispatches ({:.0} groups, {:.0} threads; {:.1} indirect), {}, {}{};",
            i + 1,
            ms(sum.ns),
            share(sum.ns),
            per(sum.direct + sum.indirect),
            per(sum.groups),
            per(sum.groups) * threads as f64,
            per(sum.indirect),
            if wave64 { "64-lane" } else { "not 64-lane" },
            loops.word(),
            role.word(),
        ));
    }
    // The title's own ray tracing, over every pipeline that ran.
    text.push_str(&format!(
        " ray tracing: the structure builder {:.2} ms {:.1}%, {:.1} dispatches; programs that walk structures {:.2} ms {:.1}%, {:.1} dispatches;",
        ms(builder.ns),
        share(builder.ns),
        per(builder.direct + builder.indirect),
        ms(walks.ns),
        share(walks.ns),
        per(walks.direct + walks.indirect),
    ));
    text.push_str(&format!(
        " pipelines not told apart (past the budget's cut for them) {:.2} ms {:.1} dispatches; programs with a loop: \
         {:.1} dispatches {:.2} ms, of them with a loop that reads memory (gathers) {:.1} dispatches {:.2} ms, with a loop shaped as a poll of memory {:.1} dispatches {:.2} ms;          programs whose loops are not known (yet) {:.1} dispatches {:.2} ms",
        ms(mixed.ns),
        per(mixed.direct + mixed.indirect),
        per(looped.direct + looped.indirect),
        ms(looped.ns),
        per(gathers.direct + gathers.indirect),
        ms(gathers.ns),
        per(polled.direct + polled.indirect),
        ms(polled.ns),
        per(unknown.direct + unknown.indirect),
        ms(unknown.ns),
    ));
    text
}

/// At the run's end (once): the table over the steady state, the last two
/// thirds of the seconds that had pipelines (by seconds, as a short run's
/// `[frame_time.steady]`).
pub(super) fn steady_line() {
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.swap(true, Ordering::Relaxed) {
        return;
    }
    let seconds = SECONDS.lock().unwrap_or_else(|e| e.into_inner());
    let Some((frames, measured, sums)) = steady(&seconds) else {
        return;
    };
    let roles = steady_roles(&seconds);
    let (ranked, mixed) = ranked(sums);
    let until = std::time::Instant::now() + LOOK_BUDGET;
    tracing::info!(
        "{}",
        table_line("the steady state, the run's last two thirds of seconds", frames, measured, &ranked, &mixed, Some(roles), until)
    );
    cuts::at_the_end();
}

/// The ray-tracing sums ([`role_sums`]) over the same seconds as [`steady`].
fn steady_roles(seconds: &[Kept]) -> [Sum; 2] {
    let mut roles = [Sum::default(); 2];
    for kept in &seconds[seconds.len() / 3..] {
        roles[0].add(&kept.roles[0]);
        roles[1].add(&kept.roles[1]);
    }
    roles
}

/// The steady state of `seconds`: its frames, card time measured, and the
/// pipelines' sums. `None` without a second of frames after the first third.
fn steady(seconds: &[Kept]) -> Option<(f64, u64, HashMap<Pipe, Sum>)> {
    let from = seconds.len() / 3;
    let (mut frames, mut measured, mut sums) = (0.0, 0u64, HashMap::<Pipe, Sum>::new());
    for kept in &seconds[from..] {
        frames += kept.frames;
        measured += kept.measured_ns;
        for (pipe, sum) in &kept.top {
            sums.entry(*pipe).or_default().add(sum);
        }
    }
    (frames > 0.0).then_some((frames, measured, sums))
}

// ---------------------------------------------------------------------------
// Loops cut at the translation's loop limit (`VICTORY_LOOP_CUTS`).

/// The GPU address of the buffer of cut loops (`SLOT_LOOP_CUTS`), made at
/// the first dispatch that binds it; `None` if it could not be made.
pub(crate) fn loop_cuts_gpu() -> Option<u64> {
    cuts::buffer().map(|b| b.gpu)
}

/// Raises (`up`) or clears the bail word of the buffer of cut loops
/// (`victory_shader::emit::card_bail`); nothing while no dispatch has bound
/// the buffer yet (no program can be reading it).
pub(crate) fn card_bail(up: bool) {
    if let Some(b) = cuts::made() {
        b.bail(up);
    }
}

/// The buffer compute lanes cut at the loop limit count themselves in, by
/// their program's dword (`victory_shader::emit::loop_cut_slot`): read and
/// cleared once a second by the frame line, which says which pipelines' loops
/// were cut. A group whose loop is cut returns without the stores after it,
/// so its part of a pass stays unwritten: with no cut loops, none is.
mod cuts {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

    use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

    use victory_shader::emit::{LOOP_CUT_BUFFER, LOOP_CUTS};

    pub(super) struct Buffer {
        _buffer: ID3D12Resource,
        words: *const AtomicU32,
        pub(super) gpu: u64,
    }
    // SAFETY: the mapping lives as long as the buffer, which lives as long
    // as the process; its words are only touched atomically.
    unsafe impl Send for Buffer {}
    // SAFETY: as above.
    unsafe impl Sync for Buffer {}

    impl Buffer {
        /// The bail word ([`victory_shader::emit::BAIL_WORD`]): 1 up, 0 down.
        pub(super) fn bail(&self, up: bool) {
            // SAFETY: inside the mapping; the card only reads this word.
            let word = unsafe { &*self.words.add(victory_shader::emit::BAIL_WORD as usize) };
            word.store(u32::from(up), Ordering::Release);
        }
    }

    static BUFFER: OnceLock<Option<Buffer>> = OnceLock::new();

    /// The buffer if a dispatch has made it ([`buffer`]), without making it.
    pub(super) fn made() -> Option<&'static Buffer> {
        BUFFER.get().and_then(Option::as_ref)
    }

    pub(super) fn buffer() -> Option<&'static Buffer> {
        BUFFER
            .get_or_init(|| {
                let host = crate::host::host()?;
                let bytes = u64::from(LOOP_CUT_BUFFER) * 4;
                let (buffer, data) = host.shared_buffer(bytes)?;
                crate::host::name(&buffer, || "compute loops cut at the loop limit".into());
                // SAFETY: a fresh mapping of at least that many bytes.
                unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
                // SAFETY: a live buffer.
                let gpu = unsafe { buffer.GetGPUVirtualAddress() };
                Some(Buffer { _buffer: buffer, words: data.cast::<AtomicU32>().cast_const(), gpu })
            })
            .as_ref()
    }

    /// Lanes cut since the start.
    static ALL: AtomicU64 = AtomicU64::new(0);

    /// The counts since the last look, by dword, each taken (cleared), with
    /// the code offset of the loop last cut (0: not noted,
    /// `victory_shader::emit::loop_cut_heads`).
    fn take() -> Vec<(u32, u32, u32)> {
        let Some(b) = buffer() else { return Vec::new() };
        (1..LOOP_CUTS)
            .filter_map(|i| {
                // SAFETY: inside the mapping; the card adds atomically, and a
                // count it adds meanwhile is taken at the next look.
                let word = unsafe { &*b.words.add(i as usize) };
                let n = if word.load(Ordering::Relaxed) == 0 { 0 } else { word.swap(0, Ordering::Relaxed) };
                // SAFETY: as above, the head of the same program.
                let head = unsafe { &*b.words.add((LOOP_CUTS + i) as usize) };
                let head = if n > 0 { head.swap(0, Ordering::Relaxed) } else { 0 };
                (n > 0).then_some((i, n, head))
            })
            .collect()
    }

    /// The pipelines whose programs count at dword `slot`.
    fn named(slot: u32) -> Vec<String> {
        let table = super::TABLE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(table) = table.as_ref() else { return Vec::new() };
        table
            .infos
            .iter()
            .filter(|i| *i.cut_slot.get_or_init(|| slot_of(i)) == Some(slot))
            .map(|i| i.name.clone())
            .collect()
    }

    fn slot_of(info: &super::Info) -> Option<u32> {
        let programs = info.shader.as_deref()?.programs()?;
        let cs = programs.iter().find(|p| p.stage == victory_shader::HwStage::Cs)?;
        Some(victory_shader::emit::loop_cut_slot(&cs.code))
    }

    /// The frame line's second: the lanes cut, by pipeline, when any were.
    pub(super) fn second() {
        let cut = take();
        if cut.is_empty() {
            return;
        }
        let lanes: u64 = cut.iter().map(|&(_, n, _)| u64::from(n)).sum();
        let all = ALL.fetch_add(lanes, Ordering::Relaxed) + lanes;
        crate::runreport::sync(&[(victory_pipeline::report::Figure::SyncLoopCutLanes, lanes)]);
        tracing::info!("{}", line(&cut, lanes, all, named));
    }

    /// At the run's end: the lanes cut since the start, none included.
    pub(super) fn at_the_end() {
        let cut = take();
        let lanes: u64 = cut.iter().map(|&(_, n, _)| u64::from(n)).sum();
        let all = ALL.fetch_add(lanes, Ordering::Relaxed) + lanes;
        crate::runreport::sync(&[(victory_pipeline::report::Figure::SyncLoopCutLanes, lanes)]);
        let counted = if victory_shader::emit::loop_cuts() { "" } else { " (not counted: VICTORY_LOOP_CUTS=0)" };
        tracing::info!("compute lanes that left their program at the loop limit (VICTORY_LOOP_CUTS), since the start: {all}{counted}");
    }

    /// The line of a second whose cut lanes were `cut` (by dword, with the
    /// code offset plus 1 of the loop last cut, 0 if not noted), `lanes` in
    /// all, `all` since the start; `named` names a dword's pipelines.
    pub(super) fn line(cut: &[(u32, u32, u32)], lanes: u64, all: u64, named: impl Fn(u32) -> Vec<String>) -> String {
        let mut by: Vec<&(u32, u32, u32)> = cut.iter().collect();
        by.sort_by_key(|&&(slot, n, _)| (std::cmp::Reverse(n), slot));
        let mut text = format!(
            "compute lanes that left their program at the loop limit (VICTORY_LOOP_CUTS; a group so cut stores nothing \
             after the loop), a second: {lanes}, since the start {all}; by pipeline:"
        );
        for &&(slot, n, head) in by.iter().take(12) {
            let names = named(slot);
            let who = if names.is_empty() { format!("(program {slot})") } else { names.join(" or ") };
            match head {
                0 => text.push_str(&format!(" {who} {n};")),
                h => text.push_str(&format!(" {who} {n} (last at the loop at {:#x});", h - 1)),
            }
        }
        text
    }
}

// ---------------------------------------------------------------------------
// Loops, from the console program's code.

/// What `shader`'s compute program's loops are.
fn loops_of(shader: &Shader) -> Loops {
    let Some(programs) = shader.programs() else {
        return Loops::Unknown;
    };
    let Some(cs) = programs.iter().find(|p| p.stage == victory_shader::HwStage::Cs) else {
        return Loops::Unknown;
    };
    let Ok(program) = victory_shader::ir::build(&cs.code, cs.wave64, cs.vgprs) else {
        return Loops::Unknown;
    };
    loops_from(victory_shader::loops::kind(&program))
}

fn loops_from(kind: victory_shader::loops::LoopKind) -> Loops {
    use victory_shader::loops::LoopKind;
    match kind {
        LoopKind::None => Loops::None,
        LoopKind::Loop => Loops::Loop,
        LoopKind::Reads => Loops::Reads,
        LoopKind::Poll => Loops::Poll,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The line of cut loops names each count's pipelines, the most first,
    /// and the loop last cut where the program noted it.
    #[test]
    fn the_line_of_cut_loops_names_their_pipelines() {
        let named = |slot: u32| if slot == 7 { vec!["[compute a]".to_owned()] } else { Vec::new() };
        let text = cuts::line(&[(9, 3, 0), (7, 40, 0x1235)], 43, 50, named);
        assert!(text.contains("a second: 43, since the start 50"), "{text}");
        let (a, b) = (text.find("[compute a] 40 (last at the loop at 0x1234)").unwrap(), text.find("(program 9) 3;").unwrap());
        assert!(a < b, "{text}");
    }

    /// The table's words follow the shader crate's kinds one for one.
    #[test]
    fn loops_are_the_shader_crates_kinds() {
        use victory_shader::loops::LoopKind;
        assert_eq!(loops_from(LoopKind::None), Loops::None);
        assert_eq!(loops_from(LoopKind::Loop), Loops::Loop);
        assert_eq!(loops_from(LoopKind::Reads), Loops::Reads);
        assert_eq!(loops_from(LoopKind::Poll), Loops::Poll);
        assert_ne!(Loops::Reads.word(), Loops::Poll.word());
    }

    fn sum(ns: u64) -> Sum {
        Sum { ns, direct: 1, indirect: 0, groups: 4 }
    }

    /// The costliest first, the pipelines not told apart kept aside, and
    /// the report's figures of the costliest 1, 5 and 20.
    #[test]
    fn pipelines_are_ranked_and_summed() {
        let mut sums: HashMap<Pipe, Sum> = (0..30).map(|p| (p, sum(u64::from(p) * 10))).collect();
        sums.insert(MIXED, sum(1000));
        let (ranked, mixed) = ranked(sums);
        assert_eq!(mixed.ns, 1000);
        assert_eq!(ranked.len(), 30);
        assert_eq!(ranked[0], (29, sum(290)));
        assert_eq!(figures(&ranked), [30, 290, 290 + 280 + 270 + 260 + 250, (10..30).map(|p| p * 10).sum()]);
        assert_eq!(figures(&[]), [0; 4]);
    }

    /// A run's time goes to its pipeline with what it asked for; runs of no
    /// pipeline and timestamps out of order give none.
    #[test]
    fn runs_fold_into_their_pipelines() {
        let mut asked = Asked::default();
        asked.add(Some(8));
        asked.add(None);
        let m = |pipe: Pipe, dispatches: Asked| Mark { slot: 0, kind: super::super::Kind::Dispatches, pipe, dispatches };
        let marks = [m(7_000, asked), m(NO_PIPE, Asked::default()), m(7_000, asked), m(7_001, asked)];
        let ticks = [100, 150, 160, 400, 390];
        SECOND.lock().unwrap().take();
        fold(&ticks, &marks, 1_000_000_000);
        let got = SECOND.lock().unwrap().take().unwrap();
        // 50 + 240 ns for 7,000 (two runs); 7,001's timestamp is out of order.
        assert_eq!(got[&7_000], Sum { ns: 290, direct: 2, indirect: 2, groups: 16 });
        assert_eq!(got[&7_001].ns, 0);
        assert!(!got.contains_key(&NO_PIPE));
    }

    /// The table the thread aside says is the one the frame line said: the
    /// same words of the same second, whichever thread puts it together.
    #[test]
    fn the_table_aside_is_the_table_said_inline() {
        // Pipelines no dispatch put in the table: their loops are not known
        // on either thread, whatever the budget.
        let ranked: Vec<(Pipe, Sum)> = (60_000..60_030).rev().map(|p| (p, sum(u64::from(p - 59_990) * 1000))).collect();
        let mixed = sum(5000);
        let inline = table_line("a second", 12.0, 2_000_000, &ranked, &mixed, None, std::time::Instant::now() + LOOK_BUDGET);
        let table = (12.0, 2_000_000, ranked.clone(), mixed);
        let aside = std::thread::spawn(move || aside::line_of(&table)).join().unwrap();
        assert_eq!(aside, inline);
        assert!(inline.contains("the costliest 20 of 30"));
        // A budget run out leaves loops not known, as before.
        let late = table_line("a second", 12.0, 2_000_000, &ranked, &mixed, None, std::time::Instant::now());
        assert_eq!(late, inline);
    }

    /// The steady state is the last two thirds of the seconds kept.
    #[test]
    fn the_steady_state_is_the_last_two_thirds() {
        let roles = |ns: u64| [sum(ns), sum(2 * ns)];
        let kept = |frames: f64, ns: u64| Kept { frames, measured_ns: ns, top: vec![(1, sum(ns))], roles: roles(ns) };
        let seconds = [kept(1.0, 900), kept(2.0, 10), kept(3.0, 20)];
        let (frames, measured, sums) = steady(&seconds).unwrap();
        assert_eq!((frames, measured), (5.0, 30));
        assert_eq!(sums[&1].ns, 30);
        assert!(steady(&[]).is_none());
        let [builder, walks] = steady_roles(&seconds);
        assert_eq!((builder.ns, walks.ns, builder.direct), (30, 60, 2));
    }

    /// The structure builder's pipelines and those that walk structures are
    /// named in the table and summed over every pipeline that ran, the
    /// costliest or not.
    #[test]
    fn the_title_s_ray_tracing_is_told_apart() {
        let place = |role: RayRole| {
            let mut table = TABLE.lock().unwrap_or_else(|e| e.into_inner());
            let table = table.get_or_insert_with(Table::default);
            table.infos.push(Arc::new(Info {
                name: format!("[compute {role:?}]"),
                wave64: false,
                ray_role: role,
                threads: 64,
                shader: None,
                loops: OnceLock::from(Loops::None),
                cut_slot: OnceLock::new(),
            }));
            (table.infos.len() - 1) as Pipe
        };
        let (builder, walks, other) = (place(RayRole::Builder), place(RayRole::Walks), place(RayRole::None));
        // Thirty pipelines of nothing dearer than the builder's: it is past the costliest 20.
        let mut ranked: Vec<(Pipe, Sum)> = (61_000..61_030).map(|p| (p, sum(10_000))).collect();
        ranked.extend([(walks, sum(4_000_000)), (other, sum(1_000_000)), (builder, sum(500))]);
        ranked.sort_by_key(|p| std::cmp::Reverse(p.1.ns));
        let [b, w] = role_sums(&ranked);
        assert_eq!((b.ns, w.ns), (500, 4_000_000));
        let line = table_line("a second", 1.0, 10_000_000, &ranked, &Sum::default(), None, std::time::Instant::now());
        assert!(line.contains("[compute Walks] 4.00 ms 40.0%, 1.0 dispatches (4 groups, 256 threads; 0.0 indirect), not 64-lane, no loop, walks structures;"), "{line}");
        assert!(line.contains("[compute None] 1.00 ms 10.0%, 1.0 dispatches (4 groups, 256 threads; 0.0 indirect), not 64-lane, no loop;"), "{line}");
        assert!(!line.contains("[compute Builder]"), "past the costliest 20: {line}");
        assert!(
            line.contains("ray tracing: the structure builder 0.00 ms 0.0%, 1.0 dispatches; programs that walk structures 4.00 ms 40.0%, 1.0 dispatches;"),
            "{line}"
        );
        // Sums given (the steady state's, of more than the kept pipelines) are the ones said.
        let line = table_line("x", 1.0, 10_000_000, &ranked, &Sum::default(), Some([sum(2_000_000), sum(0)]), std::time::Instant::now());
        assert!(line.contains("the structure builder 2.00 ms 20.0%, 1.0 dispatches; programs that walk structures 0.00 ms"), "{line}");
    }
}
