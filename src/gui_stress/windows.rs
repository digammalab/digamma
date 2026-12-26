//! Own-process counters for the opt-in GUI diagnostic build. No input injection.
use std::{io, mem::size_of, ptr};
use windows_sys::Win32::System::{
    Performance::*,
    ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX},
    Threading::{GetCurrentProcess, GetProcessHandleCount},
};

pub(super) struct Counters {
    pub working_set: usize,
    pub peak_working_set: usize,
    pub private: usize,
    pub handles: u32,
    pub dedicated: Option<u64>,
    pub shared: Option<u64>,
}

pub(super) struct Sampler {
    query: PDH_HQUERY,
    dedicated: PDH_HCOUNTER,
    shared: PDH_HCOUNTER,
}

impl Sampler {
    pub fn new() -> Self {
        let mut sampler = Self {
            query: ptr::null_mut(),
            dedicated: ptr::null_mut(),
            shared: ptr::null_mut(),
        };
        // SAFETY: PDH owns the query and counters; all output pointers are valid.
        // Failure leaves GPU measurements unavailable, never a fabricated zero.
        unsafe {
            if PdhOpenQueryW(ptr::null(), 0, &mut sampler.query) != 0 {
                return sampler;
            }
            for (name, counter) in [
                ("Dedicated Usage", &mut sampler.dedicated),
                ("Shared Usage", &mut sampler.shared),
            ] {
                let path: Vec<u16> = format!("\\GPU Process Memory(*)\\{name}\0")
                    .encode_utf16()
                    .collect();
                if PdhAddEnglishCounterW(sampler.query, path.as_ptr(), 0, counter) != 0 {
                    *counter = ptr::null_mut();
                }
            }
            PdhCollectQueryData(sampler.query);
        }
        sampler
    }

    pub fn sample(&self) -> io::Result<Counters> {
        let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let mut memory = PROCESS_MEMORY_COUNTERS_EX {
            cb: size,
            ..Default::default()
        };
        let mut handles = 0;
        // SAFETY: this process's pseudo-handle and correctly sized writable outputs.
        unsafe {
            let process = GetCurrentProcess();
            if GetProcessMemoryInfo(
                process,
                (&mut memory as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
                size,
            ) == 0
                || GetProcessHandleCount(process, &mut handles) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        // SAFETY: live query handle; PDH writes only to its owned query state.
        let gpu_ok = !self.query.is_null() && unsafe { PdhCollectQueryData(self.query) } == 0;
        Ok(Counters {
            working_set: memory.WorkingSetSize,
            peak_working_set: memory.PeakWorkingSetSize,
            private: memory.PrivateUsage,
            handles,
            dedicated: gpu_ok.then(|| gpu_bytes(self.dedicated)).flatten(),
            shared: gpu_ok.then(|| gpu_bytes(self.shared)).flatten(),
        })
    }
}

fn gpu_bytes(counter: PDH_HCOUNTER) -> Option<u64> {
    if counter.is_null() {
        return None;
    }
    let mut bytes = 0_u32;
    let mut count = 0_u32;
    // SAFETY: first call requests buffer size, with no output buffer.
    if unsafe {
        PdhGetFormattedCounterArrayW(
            counter,
            PDH_FMT_LARGE,
            &mut bytes,
            &mut count,
            ptr::null_mut(),
        )
    } != PDH_MORE_DATA
    {
        return None;
    }
    // usize storage provides sufficient alignment for the Windows counter structs
    // and their trailing UTF-16 strings. PDH may change size between the two calls;
    // that case is unavailable for this sample and can be retried on the next one.
    let mut buffer = vec![0_usize; (bytes as usize).div_ceil(size_of::<usize>())];
    // SAFETY: aligned writable buffer has at least `bytes` bytes; the returned
    // item count and all name pointers are bounded below before dereferencing.
    unsafe {
        let base = buffer.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
        if PdhGetFormattedCounterArrayW(counter, PDH_FMT_LARGE, &mut bytes, &mut count, base) != 0
            || (count as usize).checked_mul(size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>())?
                > buffer.len() * size_of::<usize>()
        {
            return None;
        }
        let start = buffer.as_ptr() as usize;
        let end = start + buffer.len() * size_of::<usize>();
        let prefix = format!("pid_{}_", std::process::id());
        let mut total = None::<u64>;
        for index in 0..count as usize {
            let item = &*base.add(index);
            let name_start = item.szName as usize;
            if name_start < start || name_start >= end || !name_start.is_multiple_of(2) {
                continue;
            }
            let name = std::slice::from_raw_parts(item.szName, (end - name_start) / 2);
            let Some(length) = name.iter().position(|&c| c == 0) else {
                continue;
            };
            if String::from_utf16_lossy(&name[..length]).starts_with(&prefix)
                && matches!(
                    item.FmtValue.CStatus,
                    PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA
                )
                && item.FmtValue.Anonymous.largeValue >= 0
            {
                total = Some(
                    total
                        .unwrap_or(0)
                        .checked_add(item.FmtValue.Anonymous.largeValue as u64)?,
                );
            }
        }
        total
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        if !self.query.is_null() {
            // SAFETY: this sampler exclusively owns the query and its counters.
            unsafe {
                PdhCloseQuery(self.query);
            }
        }
    }
}
