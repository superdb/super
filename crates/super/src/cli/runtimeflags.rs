//! Runtime flags (Go's `cli/runtimeflags`): memory limits.

use std::cell::Cell;
use std::rc::Rc;

use super::auto::Bytes;
use crate::goflag::FlagSet;

/// Go's `agg.MaxValueSize`, the default of `-aggmem`.
const AGG_MAX_VALUE_SIZE: u64 = 1024 * 1024 * 1024;

/// Go's `defaultMemMaxBytes`: about an eighth of the system's memory,
/// between 128 MiB and 1 GiB.
fn default_mem_max_bytes() -> u64 {
    let tm = total_memory();
    const GIG: u64 = 1024 * 1024 * 1024;
    match tm {
        t if t <= GIG => 128 * 1024 * 1024,
        t if t <= 2 * GIG => 256 * 1024 * 1024,
        t if t <= 4 * GIG => 512 * 1024 * 1024,
        _ => GIG,
    }
}

/// The system's physical memory in bytes (Go's `memory.TotalMemory`), or
/// 0 if it can't be found.
fn total_memory() -> u64 {
    // SAFETY: sysconf only reads system configuration.
    let (pages, size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    if pages <= 0 || size <= 0 {
        return 0;
    }
    pages as u64 * size as u64
}

/// The memory-limit flags.
#[derive(Default)]
pub struct Flags {
    agg_mem_max: Rc<Cell<i64>>,
    sort_mem_max: Rc<Cell<i64>>,
}

impl Flags {
    /// Defines the flags (Go's `SetFlags`).
    pub fn set_flags(&mut self, fs: &mut FlagSet) {
        let (v, cell) = Bytes::new_auto(AGG_MAX_VALUE_SIZE);
        self.agg_mem_max = cell;
        fs.var(
            Box::new(v),
            "aggmem",
            "maximum memory used per aggregate function value in MiB, MB, etc",
        );
        let (v, cell) = Bytes::new_auto(default_mem_max_bytes());
        self.sort_mem_max = cell;
        fs.var(
            Box::new(v),
            "sortmem",
            "maximum memory used by sort in MiB, MB, etc",
        );
    }

    /// Checks the flags (Go's `Init`).  Go sets the limits in globals of
    /// the aggregate and sort operators; the Rust runtime doesn't take
    /// them yet (see port/DIVERGENCES.md).
    pub fn init(&self) -> Result<(), String> {
        if self.agg_mem_max.get() <= 0 {
            return Err("aggmem value must be greater than zero".into());
        }
        if self.sort_mem_max.get() <= 0 {
            return Err("sortmem value must be greater than zero".into());
        }
        Ok(())
    }
}
