//! The unified-memory pager (`VICTORY_PAGER=<stage>`; stage 1, one CPU
//! dirty log, is [`dirty`]): one owner of every title page's state, replacing, stage by stage, the
//! mechanisms that keep title memory and the host's copies of it alike
//! today. Stage 0 builds what every later stage is judged by: the
//! unified-memory scene of the demo title (`victory_standin::scene::unified`,
//! `--memory`), the run report's `[memory.sync]` (each mechanism's bytes
//! looked at and found changed, holes, cut loops, host bytes per title
//! byte), the walk of the address space in `[memory.map]` (`memwalk`), and
//! the standing check at quiet points (`VICTORY_SYNC_CHECK`,
//! `host::upcheck`). This module holds no code yet; what follows is the
//! design of the one Stage 0 piece left for Stage 1, which needs the write
//! watch's guards (`watch.rs`) to change first.
//!
//! # The read-sampling guard
//!
//! **What it measures.** Of the 4 KiB pages a landing puts shader writes
//! into (`land.rs`, `host::relay_land`), which share the title's CPU reads
//! before the card writes them again, and how soon. That share decides what
//! Stage 4 lands eagerly (in the flight's tail) and what it leaves on the
//! card until a CPU fault: a run lands megabytes a frame, and most of it is
//! likely read by nobody but the next draw.
//!
//! **How.** After a landing, a sample of its pages (one in
//! `VICTORY_PAGER_READ_SAMPLE`, off by default; chosen by a hash of the page
//! number and the landing's number, so that the sample moves over the pages
//! from landing to landing) is made unreadable to the title's threads. The
//! first fault on a sampled page counts it as read (with the time since its
//! landing and the mechanism that landed it: a copy in the card's memory,
//! one in the PC's, title memory by address), and gives the page back the
//! protection the write watch's guards want for it; a sampled page the next
//! landing reaches unread counts as not read and leaves the sample then.
//! Counters, taken by the frame line like the others: pages sampled, read,
//! landed again unread, and the reads by age (under a frame, under four,
//! later). `[memory.sync]` says the share read and the bytes a pull landing
//! would have spared.
//!
//! **Why it waits for Stage 1.** The guards of `watch.rs` already own the
//! protection of title pages (read-only views, the fault handler that opens
//! a guarded block on the title's first write and notes it), and an engineer
//! is changing that file now. A second owner of the same protections would
//! race it: a sampled page made unreadable over a guard would lose the
//! guard's state when the read fault restores it, and a write fault on a
//! sampled page must still reach the guard's handler. So the sample is a
//! state of the one dirty log Stage 1 makes (`pager/dirty.rs`): the log
//! keeps, per page, "guarded for writes", "sampled for reads" or both, and
//! one handler serves both faults (a read fault on a page sampled and
//! guarded leaves it guarded, read-only; a write fault opens it and ends the
//! sample as read).
//!
//! **What it must leave alone.** Our own reads of title memory: refreshes
//! and compares read through `host::copy_mapped`/`read_into` and views of
//! our own (`inplace::beside`), which never touch the title's protections,
//! and the landing threads write beside the guards. Pages a runtime call is
//! mapping (`title_memory_remapping`) are not sampled until it is done. A
//! page the title's own code reads in a loop (a poll of a label, a wait for
//! a value: `list::ValueWait`) costs one fault per landing at most, as the
//! sample is taken off at the first read.
//!
//! **What it costs.** One protection change per sampled page per landing
//! and one fault per sampled page read: at one in 64 of the ~1,100 pages a
//! frame of a run lands, about 17 calls and fewer faults a frame.

pub(crate) mod dirty;
