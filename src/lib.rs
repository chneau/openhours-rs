use chrono::{
    Datelike, DateTime, Duration, NaiveDateTime, NaiveTime, Offset, TimeZone, Timelike, Weekday,
};
use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::cell::UnsafeCell;
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

pub const MINUTES_PER_WEEK: usize = 7 * 24 * 60; // 10,080
pub const BITMASK_WORDS: usize = (MINUTES_PER_WEEK + 63) / 64; // 158

/// Precomputed flags stored in [`OpenHoursInner::wmeta`] so the empty / 24-7 guards
/// are a single byte test instead of chasing the `windows` slice.
const FLAG_EMPTY: u8 = 0x20;
const FLAG_ALWAYS_OPEN: u8 = 0x40;
const FLAG_MASK: u8 = FLAG_EMPTY | FLAG_ALWAYS_OPEN;

/// `OpenHoursInner::state` bits. Owned payloads (only reachable through handles, not the
/// intern pool) defer their first lazy-table query to a direct window scan so one-shot
/// `parse_uncached` callers do not pay to materialize week-sized tables; a second query
/// builds the table as usual.
const STATE_BITMASK_USED: u8 = 1;
const STATE_TABLE_USED: u8 = 2;

/// Low pointer bit tagging an owned (`parse_uncached`) handle. Both `OpenHoursInner`
/// and `OwnedInner` are at least 8-byte aligned, so the bit is always free and lets
/// Clone/Drop distinguish owned handles without touching the payload.
const OWNED_TAG: usize = 1;

/// High bit of a packed query-table entry: set when the week-minute is open.
const OPEN_FLAG: u64 = 1 << 63;
/// All packed query-table fields are in seconds (`<= MINUTES_PER_WEEK * 60 = 604800`),
/// which fits 20 bits, so none of the query paths need to multiply by 60 again.
const SEC_FIELD_BITS: u32 = 20;
const SEC_MASK: u64 = (1u64 << SEC_FIELD_BITS) - 1;
/// Seconds to the next state change: the window end for an open minute, or the
/// next window start for a closed minute (`<= MINUTES_PER_WEEK * 60`).
/// (Stored in bits `0..20`.)
/// For an open minute: seconds until the next window starts after the current
/// open run ends (week-wrapped, `60..=MINUTES_PER_WEEK * 60`).
const NEXT_START_SHIFT: u32 = SEC_FIELD_BITS;
/// For both states: the full length in seconds of the next window start that the
/// query should consider (the extended wrap-around run for the last window).
const NEXT_LEN_SHIFT: u32 = 2 * SEC_FIELD_BITS;

/// High bit of [`Interned::key_len`]: set when the stored expression cannot be embedded
/// verbatim between JSON string quotes (it contains a quote, backslash or control byte).
/// The low 31 bits hold the key length, so one length word serves both inline and long
/// keys on the hit path with no sentinel branch.
const KEY_NOT_JSON: u32 = 1 << 31;
const KEY_LEN_MASK: u32 = !KEY_NOT_JSON;
/// Byte offset inside an [`Interned`] allocation where the key bytes begin, immediately
/// after the `outer`, `inner` and `key_len` header fields.
const KEY_OFFSET: usize = std::mem::offset_of!(Interned, key_len) + std::mem::size_of::<u32>();

const fn day_pair_index(a: u8, b: u8) -> usize {
    (((a - b'a') as usize) << 5) | (b - b'a') as usize
}

/// Maps two ASCII weekday letters (lowercased via `| 0x20`) to Monday=0..Sunday=6,
/// with `u8::MAX` for any other pair. A 32x32 power-of-two stride lets the hot
/// lookup index with shifts instead of the small multiply a 26x26 grid needs.
const DAY_PAIR: [u8; 32 * 32] = {
    let mut t = [u8::MAX; 32 * 32];
    t[day_pair_index(b'm', b'o')] = 0;
    t[day_pair_index(b't', b'u')] = 1;
    t[day_pair_index(b'w', b'e')] = 2;
    t[day_pair_index(b't', b'h')] = 3;
    t[day_pair_index(b'f', b'r')] = 4;
    t[day_pair_index(b's', b'a')] = 5;
    t[day_pair_index(b's', b'u')] = 6;
    t
};

/// Popcount for the 7-bit weekday masks used by the parser (avoids the SWAR
/// sequence LLVM emits for `u8::count_ones` on baseline x86-64).
const POPCOUNT7: [u8; 128] = {
    let mut t = [0u8; 128];
    let mut i = 0;
    while i < 128 {
        t[i] = (i as u8).count_ones() as u8;
        i += 1;
    }
    t
};

/// Pool-owned immutable cache entry for one interned expression.
///
/// The entry is a single manually managed allocation: the three header fields below are
/// followed immediately by the key bytes at [`KEY_OFFSET`]. All key lengths use the same
/// layout (no heap pointer chase for long expressions), so the lock-free lookup caches
/// can store one thin pointer and a hit compares the key directly from this allocation.
/// The allocation is addressed through raw pointers and the [`PoolEntry`] word box that
/// owns it; no `&Interned` reference is ever formed for the variable-sized allocation.
#[repr(C)]
struct Interned {
    outer: *const OpenHours,
    inner: *const OpenHoursInner,
    key_len: u32,
}

const _: () = {
    assert!(std::mem::offset_of!(Interned, key_len) == 16);
    assert!(std::mem::size_of::<Interned>() == 24);
};

// SAFETY: both pointers refer to immutable, `Send + Sync` intern-pool payloads that
// live for the process lifetime; the key bytes are immutable after construction.
unsafe impl Send for Interned {}
unsafe impl Sync for Interned {}

impl Interned {
    #[inline(always)]
    unsafe fn outer(p: *const Self) -> *const OpenHours {
        unsafe { (*p).outer }
    }

    #[inline(always)]
    unsafe fn inner(p: *const Self) -> *const OpenHoursInner {
        unsafe { (*p).inner }
    }

    #[inline(always)]
    unsafe fn key_bytes<'a>(p: *const Self) -> &'a [u8] {
        let n = (unsafe { (*p).key_len } & KEY_LEN_MASK) as usize;
        unsafe { std::slice::from_raw_parts((p as *const u8).add(KEY_OFFSET), n) }
    }

    /// Allocates and fills one pool-owned entry, returning its owning word buffer and
    /// the typed pointer to the same allocation. Words (rather than bytes) keep the
    /// header aligned and let the owning `Box` free the exact allocation.
    fn alloc(
        key: &str,
        outer: *const OpenHours,
        inner: *const OpenHoursInner,
    ) -> (Box<[u64]>, *const Interned) {
        let bytes = key.as_bytes();
        let n = bytes.len();
        assert!(n <= KEY_LEN_MASK as usize, "opening_hours expression too long");
        let words = (KEY_OFFSET + n + 7) / 8;
        let mut data = vec![0u64; words].into_boxed_slice();
        let p = data.as_mut_ptr().cast::<u8>();
        unsafe {
            p.cast::<*const OpenHours>().write(outer);
            p.add(8).cast::<*const OpenHoursInner>().write(inner);
            let json_flag = if OpenHours::is_json_plain(bytes) { 0 } else { KEY_NOT_JSON };
            p.add(16).cast::<u32>().write(n as u32 | json_flag);
            if n > 0 {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(KEY_OFFSET), n);
            }
        }
        let entry = data.as_ptr().cast::<Interned>();
        (data, entry)
    }

    /// True when the key bytes can be embedded verbatim between JSON string quotes, so a
    /// matched `from_json` payload needs no unescaping or re-validation.
    #[inline(always)]
    unsafe fn is_json_plain(p: *const Self) -> bool {
        unsafe { (*p).key_len & KEY_NOT_JSON == 0 }
    }

    #[inline(always)]
    unsafe fn key_eq(p: *const Self, target: &[u8]) -> bool {
        let key = unsafe { Self::key_bytes(p) };
        key.len() == target.len() && OpenHours::bytes_eq(key, target)
    }
}

/// Pool map value: pins the immutable [`Interned`] entry while owning the strong `Arc`
/// references that keep both payloads alive for the lifetime of the pool.
struct PoolEntry {
    interned: Box<[u64]>,
    // Strong references keeping both payloads alive for as long as the pool entry.
    _outer: Arc<OpenHours>,
    _inner: Arc<OpenHoursInner>,
}

impl PoolEntry {
    #[inline(always)]
    fn interned_ptr(&self) -> *const Interned {
        self.interned.as_ptr().cast()
    }
}

static INTERN_POOL: LazyLock<RwLock<FxHashMap<String, PoolEntry>>> =
    LazyLock::new(|| RwLock::new(FxHashMap::default()));

/// Direct-mapped single-entry L1 cache of pool-owned entry pointers for `parse`,
/// `parse_owned` and `from_json`.
static L1_CACHE: AtomicPtr<Interned> = AtomicPtr::new(std::ptr::null_mut());
const L2_SETS: usize = 128;
/// Small 2-way set-associative L2 cache in front of the global pool map.
static L2_CACHE: [AtomicPtr<Interned>; L2_SETS * 2] =
    [const { AtomicPtr::new(std::ptr::null_mut()) }; L2_SETS * 2];

/// Single-entry value cache for the current calendar date's week-minute base
/// (`weekday * 1440`). Query loops overwhelmingly hit the same date repeatedly; the
/// packed key is `(year << 9 | ordinal) << 16 | base`, written and read as one relaxed
/// atomic so a hit always observes a matching key/base pair. Purely a cache of a pure
/// function, so races can only cause extra recomputation, never stale results.
static DAY_BASE_CACHE: AtomicU64 = AtomicU64::new(0);

static ALWAYS_OPEN_INNER: LazyLock<Arc<OpenHoursInner>> = LazyLock::new(|| {
    let mut bm = vec![!0u64; BITMASK_WORDS];
    let rem = MINUTES_PER_WEEK % 64;
    if rem != 0 {
        bm[BITMASK_WORDS - 1] = (1u64 << rem) - 1;
    }
    let bm_arr: Box<[u64; BITMASK_WORDS]> = bm.into_boxed_slice().try_into().unwrap();
    let bm_ptr = Box::into_raw(bm_arr);
    let (windows, mut wmeta) = Windows::from_inline(
        [
            TimeWindow {
                start: 0,
                end: MINUTES_PER_WEEK as u16,
            },
            TimeWindow { start: 0, end: 0 },
            TimeWindow { start: 0, end: 0 },
            TimeWindow { start: 0, end: 0 },
            TimeWindow { start: 0, end: 0 },
        ],
        1,
    );
    wmeta |= FLAG_ALWAYS_OPEN;
    Arc::new(OpenHoursInner {
        raw: RawStr::from_str("24/7"),
        windows,
        wmeta,
        bitmask: AtomicPtr::new(bm_ptr),
        succ: AtomicPtr::new(std::ptr::null_mut()),
        state: AtomicU8::new(0),
    })
});

static ALWAYS_OPEN: LazyLock<Arc<OpenHours>> = LazyLock::new(|| {
    Arc::new(OpenHours::interned(Arc::as_ptr(&ALWAYS_OPEN_INNER)))
});

static EMPTY_INNER: LazyLock<Arc<OpenHoursInner>> = LazyLock::new(|| {
    let bm_arr: Box<[u64; BITMASK_WORDS]> =
        vec![0u64; BITMASK_WORDS].into_boxed_slice().try_into().unwrap();
    let bm_ptr = Box::into_raw(bm_arr);
    let (windows, mut wmeta) =
        Windows::from_inline([TimeWindow { start: 0, end: 0 }; INLINE_WINDOWS], 0);
    wmeta |= FLAG_EMPTY;
    Arc::new(OpenHoursInner {
        raw: RawStr::from_str(""),
        windows,
        wmeta,
        bitmask: AtomicPtr::new(bm_ptr),
        succ: AtomicPtr::new(std::ptr::null_mut()),
        state: AtomicU8::new(0),
    })
});

static EMPTY: LazyLock<Arc<OpenHours>> = LazyLock::new(|| {
    Arc::new(OpenHours::interned(Arc::as_ptr(&EMPTY_INNER)))
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TimeWindow {
    pub start: u16,
    pub end: u16,
}

/// Bytes in the stored expression's self-describing small-string buffer: either up
/// to 17 inline bytes plus a trailing length byte, or a heap `(ptr, len)` pair plus
/// a `RAW_HEAP` tag. Keeping it 18 bytes, with 5 inline windows and a single-byte
/// metadata word, makes `OpenHoursInner` exactly 56 bytes so an owned uncached
/// payload plus its one-word refcount fits one 64-byte allocation.
const RAW_DATA: usize = 18;
const INLINE_RAW: usize = RAW_DATA - 1;
const RAW_HEAP: u8 = u8::MAX;
const INLINE_WINDOWS: usize = 5;

/// Small-string optimization for the stored expression: schedules up to 17 bytes
/// (the common single-rule case) live inline in the payload, avoiding a separate
/// heap allocation and an extra pointer chase on cache hits.
///
/// The last byte tags the layout (inline length or `RAW_HEAP`) so the cache hit path
/// needs no separate length field or enum tag; long expressions store their heap
/// pointer and length in the leading bytes of `data`. All multi-byte accesses use
/// unaligned loads, so the struct stays byte-aligned and packs tightly with `Windows`
/// inside `OpenHoursInner`.
struct RawStr {
    data: [u8; RAW_DATA],
}

impl RawStr {
    #[inline(always)]
    fn from_str(s: &str) -> Self {
        let n = s.len();
        let mut rs = RawStr {
            data: [0u8; RAW_DATA],
        };
        if n <= INLINE_RAW {
            // Copy at most 17 bytes with overlapping fixed-width loads/stores; a
            // runtime-length `copy_from_slice` lowers to an out-of-line `memcpy` call.
            unsafe { Self::copy_inline(rs.data.as_mut_ptr(), s.as_ptr(), n) };
            rs.data[INLINE_RAW] = n as u8;
        } else {
            let ptr = Box::into_raw(Box::<str>::from(s)) as *mut u8;
            rs.data[..8].copy_from_slice(&(ptr as usize).to_ne_bytes());
            rs.data[8..16].copy_from_slice(&n.to_ne_bytes());
            rs.data[INLINE_RAW] = RAW_HEAP;
        }
        rs
    }

    /// Copies `n <= INLINE_RAW` bytes without reading outside `src[..n]` or writing
    /// outside `dst[..n]`. Overlapping loads/stores cover the tail.
    #[inline(always)]
    unsafe fn copy_inline(dst: *mut u8, src: *const u8, n: usize) {
        unsafe {
            if n >= 16 {
                (dst as *mut u128).write_unaligned((src as *const u128).read_unaligned());
                if n > 16 {
                    *dst.add(16) = *src.add(16);
                }
            } else if n >= 8 {
                (dst as *mut u64).write_unaligned((src as *const u64).read_unaligned());
                (dst.add(n - 8) as *mut u64)
                    .write_unaligned((src.add(n - 8) as *const u64).read_unaligned());
            } else if n >= 4 {
                (dst as *mut u32).write_unaligned((src as *const u32).read_unaligned());
                (dst.add(n - 4) as *mut u32)
                    .write_unaligned((src.add(n - 4) as *const u32).read_unaligned());
            } else if n >= 2 {
                (dst as *mut u16).write_unaligned((src as *const u16).read_unaligned());
                (dst.add(n - 2) as *mut u16)
                    .write_unaligned((src.add(n - 2) as *const u16).read_unaligned());
            } else if n == 1 {
                *dst = *src;
            }
        }
    }

    #[inline(always)]
    fn tag(&self) -> u8 {
        self.data[INLINE_RAW]
    }

    #[inline(always)]
    fn heap_ptr(&self) -> *mut u8 {
        usize::from_ne_bytes(self.data[..8].try_into().unwrap()) as *mut u8
    }

    #[inline(always)]
    fn heap_len(&self) -> usize {
        usize::from_ne_bytes(self.data[8..16].try_into().unwrap())
    }

    #[inline(always)]
    fn as_str(&self) -> &str {
        let tag = self.tag();
        if tag != RAW_HEAP {
            unsafe { std::str::from_utf8_unchecked(&self.data[..tag as usize]) }
        } else {
            let ptr = self.heap_ptr();
            let n = self.heap_len();
            unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(ptr, n)) }
        }
    }

}

impl Drop for RawStr {
    #[inline]
    fn drop(&mut self) {
        if self.tag() == RAW_HEAP {
            let ptr = self.heap_ptr();
            let n = self.heap_len();
            unsafe {
                let bytes = std::slice::from_raw_parts_mut(ptr, n);
                let s = std::str::from_utf8_unchecked_mut(bytes);
                drop(Box::from_raw(s as *mut str));
            }
        }
    }
}

impl fmt::Debug for RawStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl PartialEq for RawStr {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}
impl Eq for RawStr {}

/// Small-vector storage for the baked disjoint windows. Up to 5 windows (covers
/// typical daily schedules, including a full Monday-Friday range) live inline in the
/// payload; larger schedules spill to a boxed slice.
///
/// The inline payload and the thin `(ptr, len)` heap descriptor share a 20-byte,
/// 2-byte-aligned union (the heap descriptor is stored as raw bytes so its 8-byte
/// pointer does not force the union up to 24 bytes). A metadata byte kept beside it
/// in `OpenHoursInner` holds the inline length, heap marker and the empty/24-7 flags.
#[repr(C)]
union WindowsData {
    inline: [TimeWindow; INLINE_WINDOWS],
    heap: [u8; 10],
}

/// Heap variant marker in the windows metadata byte; bits 0..=3 hold the inline
/// window count, and higher bits hold [`FLAG_EMPTY`] / [`FLAG_ALWAYS_OPEN`].
const WINDOWS_HEAP: u8 = 0x10;
const WINDOWS_COUNT_MASK: u8 = 0x0f;

struct Windows {
    data: WindowsData,
}

impl Windows {
    #[inline(always)]
    fn from_inline(data: [TimeWindow; INLINE_WINDOWS], len: u8) -> (Self, u8) {
        debug_assert!(len as usize <= INLINE_WINDOWS);
        (Windows { data: WindowsData { inline: data } }, len)
    }

    #[inline(always)]
    fn from_heap(windows: Box<[TimeWindow]>) -> (Self, u8) {
        let len = windows.len();
        debug_assert!(len <= u16::MAX as usize);
        let ptr = Box::into_raw(windows) as *mut TimeWindow;
        let mut heap = [0u8; 10];
        heap[..8].copy_from_slice(&(ptr as usize).to_ne_bytes());
        heap[8..].copy_from_slice(&(len as u16).to_ne_bytes());
        (Windows { data: WindowsData { heap } }, WINDOWS_HEAP)
    }

    #[inline(always)]
    fn heap_ptr(&self) -> *mut TimeWindow {
        let heap = unsafe { self.data.heap };
        usize::from_ne_bytes(heap[..8].try_into().unwrap()) as *mut TimeWindow
    }

    #[inline(always)]
    fn heap_len(&self) -> usize {
        let heap = unsafe { self.data.heap };
        u16::from_ne_bytes(heap[8..].try_into().unwrap()) as usize
    }

    #[inline(always)]
    fn as_slice(&self, meta: u8) -> &[TimeWindow] {
        unsafe {
            if meta & WINDOWS_HEAP != 0 {
                std::slice::from_raw_parts(self.heap_ptr(), self.heap_len())
            } else {
                let len = (meta & WINDOWS_COUNT_MASK) as usize;
                // Every inline constructor enforces this count; avoid a slice bounds
                // check on the hot window-scan / public accessor paths.
                debug_assert!(len <= INLINE_WINDOWS);
                let ptr = std::ptr::addr_of!(self.data.inline).cast::<TimeWindow>();
                std::slice::from_raw_parts(ptr, len)
            }
        }
    }

    /// Frees the heap slice if this is a heap-backed schedule.
    #[inline(always)]
    unsafe fn free(&mut self, meta: u8) {
        if meta & WINDOWS_HEAP != 0 {
            let ptr = self.heap_ptr();
            let len = self.heap_len();
            let slice = std::ptr::slice_from_raw_parts_mut(ptr, len);
            unsafe { drop(Box::from_raw(slice)) };
        }
    }
}

const PARSE_INLINE_WINDOWS: usize = 16;

/// Sorted list of disjoint, non-adjacent open windows used while parsing. Rules are
/// applied directly as union/subtraction of intervals, so parsing never touches a
/// week-sized bitmask. Up to 16 windows stay on the stack; pathological schedules
/// spill to a `Vec`.
struct WindowBuf {
    inline: [TimeWindow; PARSE_INLINE_WINDOWS],
    len: usize,
    spill: Option<Vec<TimeWindow>>,
}

impl WindowBuf {
    #[inline(always)]
    fn new() -> Self {
        WindowBuf {
            inline: [TimeWindow { start: 0, end: 0 }; PARSE_INLINE_WINDOWS],
            len: 0,
            spill: None,
        }
    }

    #[inline(always)]
    fn len(&self) -> usize {
        match &self.spill {
            Some(v) => v.len(),
            None => self.len,
        }
    }

    #[inline(always)]
    fn get(&self, i: usize) -> TimeWindow {
        match &self.spill {
            Some(v) => v[i],
            None => self.inline[i],
        }
    }

    #[inline(always)]
    fn set(&mut self, i: usize, w: TimeWindow) {
        match &mut self.spill {
            Some(v) => v[i] = w,
            None => self.inline[i] = w,
        }
    }

    #[inline]
    fn insert_at(&mut self, i: usize, w: TimeWindow) {
        if let Some(v) = &mut self.spill {
            v.insert(i, w);
            return;
        }
        if self.len < PARSE_INLINE_WINDOWS {
            self.inline.copy_within(i..self.len, i + 1);
            self.inline[i] = w;
            self.len += 1;
        } else {
            let mut v = Vec::with_capacity(PARSE_INLINE_WINDOWS * 2);
            v.extend_from_slice(&self.inline[..i]);
            v.push(w);
            v.extend_from_slice(&self.inline[i..self.len]);
            self.spill = Some(v);
            self.len = 0;
        }
    }

    #[inline(always)]
    fn push_end(&mut self, w: TimeWindow) {
        if self.spill.is_none() && self.len < PARSE_INLINE_WINDOWS {
            self.inline[self.len] = w;
            self.len += 1;
        } else {
            self.insert_at(self.len(), w);
        }
    }

    #[inline(always)]
    fn remove_at(&mut self, i: usize) {
        if let Some(v) = &mut self.spill {
            v.remove(i);
        } else {
            self.inline.copy_within(i + 1..self.len, i);
            self.len -= 1;
        }
    }

    #[inline]
    fn spill_push(&mut self, w: TimeWindow) {
        let mut v = Vec::with_capacity(PARSE_INLINE_WINDOWS * 2);
        v.extend_from_slice(&self.inline[..self.len]);
        v.push(w);
        self.spill = Some(v);
        self.len = 0;
    }

    #[inline]
    fn add_range_vec(v: &mut Vec<TimeWindow>, l: u16, h: u16) {
        let mut i = 0;
        while i < v.len() && v[i].end < l {
            i += 1;
        }
        let (mut ns, mut ne) = (l, h);
        while i < v.len() && v[i].start <= ne {
            let w = v[i];
            if w.start < ns {
                ns = w.start;
            }
            if w.end > ne {
                ne = w.end;
            }
            v.remove(i);
        }
        v.insert(i, TimeWindow { start: ns, end: ne });
    }

    #[inline]
    fn remove_range_vec(v: &mut Vec<TimeWindow>, l: u16, h: u16) {
        let mut i = 0;
        while i < v.len() {
            let w = v[i];
            if w.end <= l {
                i += 1;
                continue;
            }
            if w.start >= h {
                break;
            }
            if w.start >= l && w.end <= h {
                v.remove(i);
                continue;
            }
            if w.start < l && w.end > h {
                v[i].end = l;
                v.insert(i + 1, TimeWindow { start: h, end: w.end });
                break;
            }
            if w.start < l {
                v[i].end = l;
                i += 1;
            } else {
                v[i].start = h;
                break;
            }
        }
    }

    /// Unions `[l, h)` (linear, `l < h <= MINUTES_PER_WEEK`) into the sorted window list.
    #[inline(always)]
    fn add_range(&mut self, l: usize, h: usize) {
        let (l, h) = (l as u16, h as u16);
        if let Some(v) = &mut self.spill {
            Self::add_range_vec(v, l, h);
            return;
        }
        let n = self.len;
        if n == 0 {
            self.inline[0] = TimeWindow { start: l, end: h };
            self.len = 1;
            return;
        }
        let last = self.inline[n - 1];
        if last.end < l {
            // Ranges are usually applied in chronological order: append in O(1).
            let w = TimeWindow { start: l, end: h };
            if n < PARSE_INLINE_WINDOWS {
                self.inline[n] = w;
                self.len = n + 1;
            } else {
                self.spill_push(w);
            }
            return;
        }
        if last.end == l {
            self.inline[n - 1].end = h;
            return;
        }
        if l >= last.start {
            if h > last.end {
                self.inline[n - 1].end = h;
            }
            return;
        }
        // Out-of-order or overlapping range: merge against the full inline list.
        let mut i = 0;
        while i < n && self.inline[i].end < l {
            i += 1;
        }
        let (mut ns, mut ne) = (l, h);
        while i < self.len && self.inline[i].start <= ne {
            let w = self.inline[i];
            if w.start < ns {
                ns = w.start;
            }
            if w.end > ne {
                ne = w.end;
            }
            self.inline.copy_within(i + 1..self.len, i);
            self.len -= 1;
        }
        let merged = TimeWindow { start: ns, end: ne };
        if self.len < PARSE_INLINE_WINDOWS {
            self.inline.copy_within(i..self.len, i + 1);
            self.inline[i] = merged;
            self.len += 1;
        } else {
            let mut v = Vec::with_capacity(PARSE_INLINE_WINDOWS * 2);
            v.extend_from_slice(&self.inline[..i]);
            v.push(merged);
            v.extend_from_slice(&self.inline[i..self.len]);
            self.spill = Some(v);
            self.len = 0;
        }
    }

    /// Subtracts `[l, h)` (linear, `l < h <= MINUTES_PER_WEEK`) from the sorted window list.
    #[inline]
    fn remove_range(&mut self, l: usize, h: usize) {
        let (l, h) = (l as u16, h as u16);
        if let Some(v) = &mut self.spill {
            Self::remove_range_vec(v, l, h);
            return;
        }
        let n = self.len;
        if n == 0 || self.inline[n - 1].end <= l || self.inline[0].start >= h {
            return;
        }
        let mut i = 0;
        while i < self.len {
            let w = self.inline[i];
            if w.end <= l {
                i += 1;
                continue;
            }
            if w.start >= h {
                break;
            }
            if w.start >= l && w.end <= h {
                self.inline.copy_within(i + 1..self.len, i);
                self.len -= 1;
                continue;
            }
            if w.start < l && w.end > h {
                self.inline[i].end = l;
                let right = TimeWindow { start: h, end: w.end };
                if self.len < PARSE_INLINE_WINDOWS {
                    self.inline.copy_within(i + 1..self.len, i + 2);
                    self.inline[i + 1] = right;
                    self.len += 1;
                } else {
                    let mut v = Vec::with_capacity(PARSE_INLINE_WINDOWS * 2);
                    v.extend_from_slice(&self.inline[..=i]);
                    v.push(right);
                    v.extend_from_slice(&self.inline[i + 1..self.len]);
                    self.spill = Some(v);
                    self.len = 0;
                }
                break;
            }
            if w.start < l {
                self.inline[i].end = l;
                i += 1;
            } else {
                self.inline[i].start = h;
                break;
            }
        }
    }

    /// Applies `value` to minute range `[lo, hi)`, wrapping around the week boundary.
    #[inline]
    fn apply_range(&mut self, lo: usize, hi: usize, value: bool) {
        if lo >= hi {
            return;
        }
        let n = hi - lo;
        let l = lo % MINUTES_PER_WEEK;
        if l + n <= MINUTES_PER_WEEK {
            if value {
                self.add_range(l, l + n);
            } else {
                self.remove_range(l, l + n);
            }
        } else {
            let split = l + n - MINUTES_PER_WEEK;
            if value {
                self.add_range(l, MINUTES_PER_WEEK);
                self.add_range(0, split);
            } else {
                self.remove_range(l, MINUTES_PER_WEEK);
                self.remove_range(0, split);
            }
        }
    }

    #[inline]
    fn finish(self) -> (Windows, u8) {
        if let Some(v) = self.spill {
            return Windows::from_heap(v.into_boxed_slice());
        }
        let n = self.len;
        if n <= INLINE_WINDOWS {
            let mut data = [TimeWindow { start: 0, end: 0 }; INLINE_WINDOWS];
            data[..n].copy_from_slice(&self.inline[..n]);
            Windows::from_inline(data, n as u8)
        } else {
            Windows::from_heap(self.inline[..n].to_vec().into_boxed_slice())
        }
    }
}

#[doc(hidden)]
pub struct OpenHoursInner {
    raw: RawStr,
    windows: Windows,
    /// Encodes the `Windows` variant, inline window count, and the `FLAG_EMPTY` /
    /// `FLAG_ALWAYS_OPEN` bits (see [`WINDOWS_HEAP`], [`FLAG_MASK`]).
    wmeta: u8,
    /// First-query marker bits ([`STATE_BITMASK_USED`], [`STATE_TABLE_USED`]) for owned
    /// payloads. Ownership itself is tagged in the handle pointer ([`OWNED_TAG`]).
    state: AtomicU8,
    /// Lazily built per-minute open bitmask. It is a pure function of `windows`, so
    /// parse-only workloads never allocate or populate it. The pointer is null until
    /// built and then permanently owns one boxed bitmask.
    bitmask: AtomicPtr<[u64; BITMASK_WORDS]>,
    /// Lazily built per-minute query table. `succ[m]` packs, for week-minute `m`:
    /// bit 63 open flag, bits 0..13 minutes to the next state change, bits 14..27
    /// (open minutes) minutes to the next window start after the current open run,
    /// and bits 28..41 the full length of that next candidate window. It is a pure
    /// function of `windows`, so parse-only workloads never build it.
    succ: AtomicPtr<[u64; MINUTES_PER_WEEK]>,
}

impl fmt::Debug for OpenHoursInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenHoursInner")
            .field("raw", &self.raw.as_str())
            .field("windows", &self.windows.as_slice(self.wmeta))
            .field("flags", &(self.wmeta & FLAG_MASK))
            .finish()
    }
}

impl PartialEq for OpenHoursInner {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        // Lazy tables are pure functions of `windows`; compare only the source fields
        // so equality does not depend on whether a query has run.
        self.raw == other.raw
            && self.windows.as_slice(self.wmeta) == other.windows.as_slice(other.wmeta)
    }
}
impl Eq for OpenHoursInner {}

impl Drop for OpenHoursInner {
    fn drop(&mut self) {
        unsafe { self.windows.free(self.wmeta) };
        let bm = self.bitmask.load(Ordering::Relaxed);
        if !bm.is_null() {
            unsafe { drop(Box::from_raw(bm)) };
        }
        let succ = self.succ.load(Ordering::Relaxed);
        if !succ.is_null() {
            unsafe { drop(Box::from_raw(succ)) };
        }
    }
}

impl std::hash::Hash for OpenHoursInner {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // The lazy tables are derived from `windows`, so they are excluded to keep
        // hashing deterministic regardless of whether a query has run.
        self.raw.as_str().hash(state);
        self.windows.as_slice(self.wmeta).hash(state);
    }
}

/// An interned OSM `opening_hours` schedule.
///
/// Handles produced by interning ([`parse_owned`](Self::parse_owned) and `Deserialize`)
/// are plain copied pointers into the intern pool: cloning or dropping them needs no
/// atomic refcount traffic. Uncached values (`parse_uncached`) point at a payload marked
/// `owned`, which is wrapped together with a single atomic reference count in one
/// allocation. Field access transparently dereferences into [`OpenHoursInner`].
pub struct OpenHours {
    inner: *const OpenHoursInner,
}

/// Allocation owned by handles returned from `parse_uncached` (and `FromStr`). The
/// payload is first so its pointer doubles as the `OpenHours::inner` handle; a single
/// `AtomicUsize` refcount replaces a full `Arc` header, keeping the allocation at 64
/// bytes for the common 5-window, inline-expression schedule.
#[repr(C)]
struct OwnedInner {
    inner: OpenHoursInner,
    refs: AtomicUsize,
}

/// Per-thread freelist for one-shot `OwnedInner` allocations. Mirrors the C/C++
/// pools and Zig's uncached-entry freelist so repeated un-cached parse/drop
/// cycles do not issue a malloc/free pair per object. Bounded, and freed on
/// thread exit.
const OWNED_POOL_MAX: usize = 32;
struct OwnedPool(Vec<*mut OwnedInner>);
impl Drop for OwnedPool {
    fn drop(&mut self) {
        for p in self.0.drain(..) {
            unsafe { free_owned_slot(p) };
        }
    }
}
thread_local! {
    static OWNED_POOL: UnsafeCell<OwnedPool> =
        const { UnsafeCell::new(OwnedPool(Vec::new())) };
}

#[inline(always)]
unsafe fn free_owned_slot(p: *mut OwnedInner) {
    unsafe {
        drop(Box::from_raw(
            p as *mut std::mem::MaybeUninit<OwnedInner>,
        ));
    }
}

/// Takes a fresh slot (possibly recycled) with its previous `inner` already
/// dropped and its memory otherwise uninitialized.
#[inline(always)]
unsafe fn take_owned_slot() -> *mut OwnedInner {
    let recycled = OWNED_POOL
        .try_with(|pool| unsafe { (*pool.get()).0.pop() })
        .ok()
        .flatten();
    match recycled {
        Some(p) => p,
        None => Box::into_raw(Box::<OwnedInner>::new_uninit()) as *mut OwnedInner,
    }
}

/// Drops the payload and returns the storage to the thread-local freelist (or
/// frees it once the freelist is full / unavailable).
#[inline(always)]
unsafe fn release_owned_slot(p: *mut OwnedInner) {
    unsafe {
        std::ptr::drop_in_place(std::ptr::addr_of_mut!((*p).inner));
    }
    let kept = OWNED_POOL
        .try_with(|pool| {
            let v = unsafe { &mut (*pool.get()).0 };
            if v.len() < OWNED_POOL_MAX {
                v.push(p);
                true
            } else {
                false
            }
        })
        .unwrap_or(false);
    if !kept {
        unsafe { free_owned_slot(p) };
    }
}

// SAFETY: `OpenHoursInner` is immutable after construction (the lazy tables are
// synchronized with atomics). Interned handles point at pool/static payloads that live
// forever; owned handles hold an atomic refcount wrapping the payload.
unsafe impl Send for OpenHours {}
unsafe impl Sync for OpenHours {}

impl OpenHours {
    #[inline(always)]
    fn interned(ptr: *const OpenHoursInner) -> Self {
        debug_assert_eq!(ptr as usize & OWNED_TAG, 0);
        OpenHours { inner: ptr }
    }

    #[inline(always)]
    fn owned_from_inner(inner: OpenHoursInner) -> Self {
        unsafe {
            let p = take_owned_slot();
            std::ptr::write(std::ptr::addr_of_mut!((*p).inner), inner);
            std::ptr::write(std::ptr::addr_of_mut!((*p).refs), AtomicUsize::new(1));
            OpenHours {
                inner: (p as usize | OWNED_TAG) as *const OpenHoursInner,
            }
        }
    }

    #[inline(always)]
    fn untagged(&self) -> *const OpenHoursInner {
        (self.inner as usize & !OWNED_TAG) as *const OpenHoursInner
    }

    #[inline(always)]
    fn owned_ptr(&self) -> *mut OwnedInner {
        debug_assert_eq!(std::mem::offset_of!(OwnedInner, inner), 0);
        self.untagged() as *mut OwnedInner
    }

    #[inline(always)]
    fn interned_static(inner: &Arc<OpenHoursInner>) -> Self {
        Self::interned(Arc::as_ptr(inner))
    }

    #[inline(always)]
    fn is_owned(&self) -> bool {
        self.inner as usize & OWNED_TAG != 0
    }
}

impl Clone for OpenHours {
    #[inline(always)]
    fn clone(&self) -> Self {
        if self.is_owned() {
            unsafe { (*self.owned_ptr()).refs.fetch_add(1, Ordering::Relaxed) };
        }
        OpenHours { inner: self.inner }
    }
}

impl Drop for OpenHours {
    #[inline(always)]
    fn drop(&mut self) {
        if self.is_owned() {
            unsafe {
                let p = self.owned_ptr();
                // Fast path for the common sole-owner drop: a plain Acquire load
                // avoids the locked decrement. While another handle exists the
                // count is at least 2 (clone increments before returning), so a
                // read of 1 means no clone can race; Acquire also synchronizes
                // with prior droppers' Release decrements before freeing.
                if (*p).refs.load(Ordering::Acquire) == 1 {
                    release_owned_slot(p);
                } else if (*p).refs.fetch_sub(1, Ordering::AcqRel) == 1 {
                    release_owned_slot(p);
                }
            }
        }
    }
}

impl PartialEq for OpenHours {
    #[inline(always)]
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}
impl Eq for OpenHours {}

impl std::hash::Hash for OpenHours {
    #[inline(always)]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (**self).hash(state);
    }
}

impl fmt::Debug for OpenHours {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenHours")
            .field("inner", &**self)
            .finish()
    }
}

impl std::ops::Deref for OpenHours {
    type Target = OpenHoursInner;

    #[inline(always)]
    fn deref(&self) -> &OpenHoursInner {
        unsafe { &*self.untagged() }
    }
}

impl OpenHours {
    /// Parses an OSM opening_hours expression with global lock-free caching.
    #[inline(always)]
    pub fn parse(expression: &str) -> Arc<Self> {
        if let Some(entry) = Self::cached_entry(expression) {
            let outer = unsafe { Interned::outer(entry) };
            return unsafe { Self::arc_from_interned(outer) };
        }
        Self::parse_slow(expression)
    }

    /// Cache-miss path for [`parse`](Self::parse), kept out of line so the hot hit
    /// sequence stays small enough to inline into callers.
    #[cold]
    #[inline(never)]
    fn parse_slow(expression: &str) -> Arc<Self> {
        if expression.is_empty() {
            return Arc::clone(&EMPTY);
        }
        if expression.len() == 4 && expression.eq_ignore_ascii_case("24/7") {
            return Arc::clone(&ALWAYS_OPEN);
        }

        let trimmed = Self::trim_ascii_str(expression);
        if trimmed.len() != expression.len() {
            if trimmed.is_empty() {
                return Arc::clone(&EMPTY);
            }
            if trimmed.len() == 4 && trimmed.eq_ignore_ascii_case("24/7") {
                return Arc::clone(&ALWAYS_OPEN);
            }
            if let Some(entry) = Self::cached_entry(trimmed) {
                let outer = unsafe { Interned::outer(entry) };
                return unsafe { Self::arc_from_interned(outer) };
            }
        }

        {
            let pool = INTERN_POOL.read();
            if let Some(entry) = pool.get(trimmed) {
                let interned = entry.interned_ptr();
                let outer = unsafe { Interned::outer(interned) };
                drop(pool);
                Self::remember(trimmed, interned);
                return unsafe { Self::arc_from_interned(outer) };
            }
        }

        let parsed = Arc::new(Self::parse_core(trimmed));
        let mut pool = INTERN_POOL.write();
        if let Some(entry) = pool.get(trimmed) {
            let interned = entry.interned_ptr();
            let outer = unsafe { Interned::outer(interned) };
            drop(pool);
            Self::remember(trimmed, interned);
            return unsafe { Self::arc_from_interned(outer) };
        }
        let inner_ptr = Arc::as_ptr(&parsed);
        let outer_arc = Arc::new(OpenHours::interned(inner_ptr));
        let outer_ptr = Arc::as_ptr(&outer_arc);
        let (interned, interned_ptr) = Interned::alloc(trimmed, outer_ptr, inner_ptr);
        pool.insert(
            trimmed.to_string(),
            PoolEntry {
                interned,
                _outer: outer_arc,
                _inner: parsed,
            },
        );
        drop(pool);
        Self::remember(trimmed, interned_ptr);
        unsafe { Self::arc_from_interned(outer_ptr) }
    }

    /// Like [`parse`](Self::parse), but returns an owned [`OpenHours`]. On a cache hit
    /// this is a plain pointer copy into the intern pool with no refcount traffic, which
    /// is exactly the `Deserialize` fast path.
    #[inline(always)]
    pub fn parse_owned(expression: &str) -> Self {
        if let Some(entry) = Self::cached_entry(expression) {
            return OpenHours::interned(unsafe { Interned::inner(entry) });
        }
        Self::parse_owned_slow(expression)
    }

    /// Cache-miss path for [`parse_owned`](Self::parse_owned).
    #[cold]
    #[inline(never)]
    fn parse_owned_slow(expression: &str) -> Self {
        if expression.is_empty() {
            return Self::interned_static(&EMPTY_INNER);
        }
        if expression.len() == 4 && expression.eq_ignore_ascii_case("24/7") {
            return Self::interned_static(&ALWAYS_OPEN_INNER);
        }

        let trimmed = Self::trim_ascii_str(expression);
        if trimmed.len() != expression.len() {
            if trimmed.is_empty() {
                return Self::interned_static(&EMPTY_INNER);
            }
            if trimmed.len() == 4 && trimmed.eq_ignore_ascii_case("24/7") {
                return Self::interned_static(&ALWAYS_OPEN_INNER);
            }
            if let Some(entry) = Self::cached_entry(trimmed) {
                Self::remember(trimmed, entry);
                return OpenHours::interned(unsafe { Interned::inner(entry) });
            }
        }

        {
            let pool = INTERN_POOL.read();
            if let Some(entry) = pool.get(trimmed) {
                let interned = entry.interned_ptr();
                let inner = unsafe { Interned::inner(interned) };
                drop(pool);
                Self::remember(trimmed, interned);
                return OpenHours::interned(inner);
            }
        }

        let parsed = Arc::new(Self::parse_core(trimmed));
        let mut pool = INTERN_POOL.write();
        if let Some(entry) = pool.get(trimmed) {
            let interned = entry.interned_ptr();
            let inner = unsafe { Interned::inner(interned) };
            drop(pool);
            Self::remember(trimmed, interned);
            return OpenHours::interned(inner);
        }
        let inner_ptr = Arc::as_ptr(&parsed);
        let outer_arc = Arc::new(OpenHours::interned(inner_ptr));
        let outer_ptr = Arc::as_ptr(&outer_arc);
        let (interned, interned_ptr) = Interned::alloc(trimmed, outer_ptr, inner_ptr);
        pool.insert(
            trimmed.to_string(),
            PoolEntry {
                interned,
                _outer: outer_arc,
                _inner: parsed,
            },
        );
        drop(pool);
        Self::remember(trimmed, interned_ptr);
        OpenHours::interned(inner_ptr)
    }

    /// Decodes a JSON string payload (for example `"\"Mo-Fr 08:00-17:00\""`) directly
    /// into an [`OpenHours`] handle, bypassing serde's generic deserialization path.
    ///
    /// This is the direct decoder equivalent to Java's `decodeJson` / C++'s
    /// `deserialize_json`. Repeated escape-free quoted expressions are validated by a
    /// single content comparison against the intern cache's stored expression bytes
    /// (never by pointer identity), so reusing a mutable buffer with different content
    /// always decodes the new expression. Escaped strings, surrounding JSON whitespace
    /// and malformed payloads take the cold path, which validates/decodes through
    /// `serde_json` and then interns the resulting expression; malformed JSON,
    /// non-string values and invalid escapes return an error just like
    /// `serde_json::from_str::<OpenHours>`.
    ///
    /// The standard `serde` [`Deserialize`] implementation remains available and
    /// shares the same intern cache.
    #[inline(always)]
    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        let bytes = json.as_bytes();
        let n = bytes.len();
        if n >= 2 && bytes[0] == b'"' && bytes[n - 1] == b'"' {
            let p = L1_CACHE.load(Ordering::Acquire);
            if !p.is_null()
                && unsafe {
                    let key_len = (*p).key_len;
                    key_len & KEY_NOT_JSON == 0
                        && (key_len & KEY_LEN_MASK) as usize == n - 2
                        && {
                            let key = std::slice::from_raw_parts(
                                (p as *const u8).add(KEY_OFFSET),
                                n - 2,
                            );
                            OpenHours::bytes_eq(key, &bytes[1..n - 1])
                        }
                }
            {
                return Ok(Self::interned(unsafe { Interned::inner(p) }));
            }
        }
        Self::from_json_slow(json)
    }

    /// Cold path for [`from_json`](Self::from_json): full JSON validation/unescaping
    /// followed by the cached owned-parse path.
    #[cold]
    #[inline(never)]
    fn from_json_slow(json: &str) -> Result<Self, serde_json::Error> {
        let decoded: String = serde_json::from_str(json)?;
        Ok(Self::parse_owned(&decoded))
    }

    /// Parse without consulting or populating the intern cache.
    pub fn parse_uncached(expression: &str) -> Self {
        // The simple single-rule shape rejects boundary whitespace by its fixed
        // layout, so try it on the untrimmed bytes first and skip the trim scan on
        // the common no-whitespace path. Whitespace-padded simple rules still parse
        // through the trimmed general path below.
        if let Some((mask, start, end)) = Self::parse_simple_rule_tokens(expression.as_bytes()) {
            if POPCOUNT7[mask as usize] as usize <= INLINE_WINDOWS {
                unsafe {
                    let p = take_owned_slot();
                    Self::fill_simple_whole(
                        std::ptr::addr_of_mut!((*p).inner),
                        expression,
                        mask,
                        start,
                        end,
                    );
                    std::ptr::write(std::ptr::addr_of_mut!((*p).refs), AtomicUsize::new(1));
                    return OpenHours {
                        inner: (p as usize | OWNED_TAG) as *const OpenHoursInner,
                    };
                }
            }
        }
        let trimmed = Self::trim_ascii_str(expression);
        if trimmed.is_empty() {
            return Self::interned_static(&EMPTY_INNER);
        }
        if trimmed.len() == 4 && trimmed.eq_ignore_ascii_case("24/7") {
            return Self::interned_static(&ALWAYS_OPEN_INNER);
        }
        Self::owned_from_inner(Self::parse_core_general(trimmed))
    }

    /// Reconstructs an owned `Arc<OpenHours>` from a pool-owned pointer. The intern pool
    /// keeps its strong reference alive forever, so incrementing and adopting one more
    /// reference is sound.
    #[inline(always)]
    unsafe fn arc_from_interned(ptr: *const OpenHours) -> Arc<OpenHours> {
        unsafe { Arc::increment_strong_count(ptr) };
        unsafe { Arc::from_raw(ptr) }
    }

    /// Looks up `trimmed` in the lock-free L1/L2 entry caches. A hit is accepted only
    /// after a full byte comparison against the entry's own key copy.
    #[inline(always)]
    fn cached_entry(trimmed: &str) -> Option<*const Interned> {
        let target = trimmed.as_bytes();
        let p = L1_CACHE.load(Ordering::Acquire);
        if !p.is_null() && unsafe { Interned::key_eq(p, target) } {
            return Some(p);
        }
        Self::cached_entry_l2(target)
    }

    /// L2 fallback for [`cached_entry`](Self::cached_entry), kept out of line so the
    /// single-entry L1 hit stays tiny.
    #[inline(never)]
    fn cached_entry_l2(target: &[u8]) -> Option<*const Interned> {
        let h = Self::cache_hash(target);
        let base = (h & (L2_SETS - 1)) * 2;
        for slot in 0..2 {
            let p = L2_CACHE[base + slot].load(Ordering::Acquire);
            if !p.is_null() && unsafe { Interned::key_eq(p, target) } {
                L1_CACHE.store(p, Ordering::Release);
                return Some(p);
            }
        }
        None
    }

    /// Records a pool-owned entry pointer in the L1 and L2 caches.
    #[inline]
    fn remember(trimmed: &str, entry: *const Interned) {
        L1_CACHE.store(entry.cast_mut(), Ordering::Release);
        let h = Self::cache_hash(trimmed.as_bytes());
        let base = (h & (L2_SETS - 1)) * 2;
        let old = L2_CACHE[base].swap(entry.cast_mut(), Ordering::AcqRel);
        if !old.is_null() && old != entry.cast_mut() {
            L2_CACHE[base + 1].store(old, Ordering::Release);
        }
    }

    /// Cheap sampled fingerprint for the L2 index. Collisions are harmless (the full
    /// bytes are always compared before a hit is accepted).
    #[inline(always)]
    fn cache_hash(bytes: &[u8]) -> usize {
        let n = bytes.len();
        let mut h = (n as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        if n >= 8 {
            let p = bytes.as_ptr();
            unsafe {
                h ^= Self::load_u64(p);
                h ^= Self::load_u64(p.add(n - 8)).rotate_left(29);
                if n >= 16 {
                    h ^= Self::load_u64(p.add((n >> 1) - 4)).rotate_left(47);
                }
            }
            h ^= h >> 33;
            h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
            h ^= h >> 33;
        } else {
            for &b in bytes {
                h = (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
            }
            h ^= h >> 33;
        }
        h as usize
    }

    /// Inline chunked byte equality (avoids a libc `bcmp` call on the cache-hit path).
    #[inline(always)]
    fn bytes_eq(a: &[u8], b: &[u8]) -> bool {
        let n = a.len();
        if n != b.len() {
            return false;
        }
        let (ap, bp) = (a.as_ptr(), b.as_ptr());
        unsafe {
            #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
            if (32..=64).contains(&n) {
                use core::arch::x86_64::{
                    __m256i, _mm256_loadu_si256, _mm256_or_si256, _mm256_testz_si256,
                    _mm256_xor_si256,
                };
                let diff = unsafe {
                    let a0 = _mm256_loadu_si256(ap as *const __m256i);
                    let b0 = _mm256_loadu_si256(bp as *const __m256i);
                    let a1 = _mm256_loadu_si256(ap.add(n - 32) as *const __m256i);
                    let b1 = _mm256_loadu_si256(bp.add(n - 32) as *const __m256i);
                    _mm256_or_si256(_mm256_xor_si256(a0, b0), _mm256_xor_si256(a1, b1))
                };
                return unsafe { _mm256_testz_si256(diff, diff) != 0 };
            }
            if n >= 16 {
                if Self::load_u128(ap) != Self::load_u128(bp) {
                    return false;
                }
                if n <= 16 {
                    return true;
                }
                if n <= 32 {
                    // The trailing 16 bytes overlap the first chunk and cover 16..n.
                    let tail = n - 16;
                    return Self::load_u128(ap.add(tail)) == Self::load_u128(bp.add(tail));
                }
                if Self::load_u128(ap.add(16)) != Self::load_u128(bp.add(16)) {
                    return false;
                }
                if n <= 48 {
                    // First two chunks plus a tail starting at n-16 <= 32.
                    let tail = n - 16;
                    return Self::load_u128(ap.add(tail)) == Self::load_u128(bp.add(tail));
                }
                let mut i = 32;
                while i + 16 < n {
                    if Self::load_u128(ap.add(i)) != Self::load_u128(bp.add(i)) {
                        return false;
                    }
                    i += 16;
                }
                let tail = n - 16;
                Self::load_u128(ap.add(tail)) == Self::load_u128(bp.add(tail))
            } else if n >= 8 {
                Self::load_u64(ap) == Self::load_u64(bp)
                    && Self::load_u64(ap.add(n - 8)) == Self::load_u64(bp.add(n - 8))
            } else {
                let mut i = 0;
                while i < n {
                    if *ap.add(i) != *bp.add(i) {
                        return false;
                    }
                    i += 1;
                }
                true
            }
        }
    }

    #[inline(always)]
    unsafe fn load_u128(ptr: *const u8) -> u128 {
        unsafe { (ptr as *const u128).read_unaligned() }
    }

    #[inline(always)]
    unsafe fn load_u64(ptr: *const u8) -> u64 {
        unsafe { (ptr as *const u64).read_unaligned() }
    }

    /// Returns the raw OSM expression.
    #[inline(always)]
    pub fn raw(&self) -> &str {
        self.raw.as_str()
    }

    /// Returns the slice of baked disjoint time windows.
    #[inline(always)]
    pub fn windows(&self) -> &[TimeWindow] {
        self.windows.as_slice(self.wmeta)
    }

    /// Returns true if the schedule is 24/7.
    #[inline(always)]
    pub fn is_always_open(&self) -> bool {
        self.wmeta & FLAG_ALWAYS_OPEN != 0
    }

    /// Returns true if the schedule is completely closed / empty.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.wmeta & FLAG_EMPTY != 0
    }

    /// Ultra-fast $O(1)$ scalar hardware bit testing using 64-bit integer timestamp math.
    ///
    /// The baked bitmask is the single source of truth for open/closed state: it is
    /// all-zero for an empty schedule and covers every minute of the week for `24/7`,
    /// so no separate empty / always-open branch is required.
    #[inline(always)]
    pub fn is_open<Tz: TimeZone>(&self, dt: &DateTime<Tz>) -> bool {
        self.is_open_week_min(Self::week_minute(dt))
    }

    /// Shared bitmask probe for the public point-in-time checks.
    ///
    /// One-shot `parse_uncached` payloads answer their first query from the inline
    /// window list here, avoiding an out-of-line call on that common path; later
    /// queries build and probe the bitmask.
    #[inline(always)]
    fn is_open_week_min(&self, week_min: usize) -> bool {
        let p = self.bitmask.load(Ordering::Acquire);
        if !p.is_null() {
            let word = week_min >> 6;
            let mask = 1u64 << (week_min & 63);
            return unsafe { (*p.cast::<u64>().add(word) & mask) != 0 };
        }
        if self.is_owned() {
            let st = self.state.load(Ordering::Relaxed);
            if st & STATE_BITMASK_USED == 0 {
                // Pure performance hint (the scan is always correct); a plain
                // relaxed store avoids an atomic RMW on a one-shot query.
                self.state.store(st | STATE_BITMASK_USED, Ordering::Relaxed);
                // Windows are sorted and disjoint, so the first window starting
                // after `week_min` proves no later window can contain it.
                for w in self.windows.as_slice(self.wmeta) {
                    let start = w.start as usize;
                    if week_min < start {
                        return false;
                    }
                    if week_min < w.end as usize {
                        return true;
                    }
                }
                return false;
            }
        }
        self.is_open_week_min_cold(week_min)
    }

    /// Cold first-query bitmask build for interned (and post-scan owned) payloads.
    #[cold]
    #[inline(never)]
    fn is_open_week_min_cold(&self, week_min: usize) -> bool {
        let bm = self.init_bitmask();
        let word = week_min >> 6;
        let mask = 1u64 << (week_min & 63);
        unsafe { (*bm.get_unchecked(word) & mask) != 0 }
    }

    /// Reports whether this payload is an owned (`parse_uncached`) one first seeing the
    /// lazy structure guarded by `marker`; records the marker atomically so only one
    /// concurrent first query takes the window-scan fallback.
    #[inline(always)]
    fn defer_first_table(&self, marker: u8) -> bool {
        if !self.is_owned() {
            return false;
        }
        let st = self.state.load(Ordering::Relaxed);
        if st & marker == 0 {
            // Markers are pure performance hints (the window-scan fallback is always
            // correct). A plain relaxed store avoids an atomic RMW on every one-shot
            // `parse_uncached` query; if racing first queries overwrite each other's
            // marker, both simply take the window-scan path and the table can still be
            // built by any later query that observes the marker as set.
            self.state.store(st | marker, Ordering::Relaxed);
            return true;
        }
        false
    }

    /// Point-in-time check for NaiveDateTime.
    #[inline(always)]
    pub fn is_open_naive(&self, dt: &NaiveDateTime) -> bool {
        self.is_open_week_min(Self::get_week_minute_naive(dt.weekday(), dt.hour(), dt.minute()))
    }

    /// Alias for is_open.
    #[inline(always)]
    pub fn match_time<Tz: TimeZone>(&self, dt: &DateTime<Tz>) -> bool {
        self.is_open(dt)
    }

    /// Returns the duration until the next opening window (one lazy table load).
    #[inline(always)]
    pub fn get_time_to_open<Tz: TimeZone>(&self, from: &DateTime<Tz>) -> Option<Duration> {
        let flags = self.wmeta & FLAG_MASK;
        if flags != 0 {
            return if flags == FLAG_ALWAYS_OPEN {
                Some(Duration::zero())
            } else {
                None
            };
        }

        let (t, sub_seconds, sub_nanos) = Self::week_minute_and_sub_seconds(from);
        let e = self.entry_at(t);
        if e & OPEN_FLAG != 0 {
            return Some(Duration::zero());
        }
        Some(Self::duration_from_secs((e & SEC_MASK) as i64 - sub_seconds, sub_nanos))
    }

    /// Raw query-table entry for week-minute `t`, building (or scanning for the first
    /// query of an owned payload) only when the lazy table is still absent.
    #[inline(always)]
    fn entry_at(&self, t: usize) -> u64 {
        let p = self.succ.load(Ordering::Acquire);
        if !p.is_null() {
            return unsafe { *(p.cast::<u64>()).add(t) };
        }
        self.entry_cold(t)
    }

    #[cold]
    #[inline(never)]
    fn entry_cold(&self, t: usize) -> u64 {
        if self.defer_first_table(STATE_TABLE_USED) {
            let (open, dist) = Self::next_state_windows(self.windows.as_slice(self.wmeta), t);
            let dist_secs = dist as u64 * 60;
            return if open {
                OPEN_FLAG | dist_secs
            } else {
                dist_secs
            };
        }
        let succ = self.init_succ_table();
        unsafe { *succ.get_unchecked(t) }
    }

    /// Returns the duration until an opening window with at least `required` continuous duration is available.
    #[inline(always)]
    pub fn get_time_to_open_for_duration<Tz: TimeZone>(
        &self,
        from: &DateTime<Tz>,
        required: Duration,
    ) -> Option<Duration> {
        let (wait_secs, sub_seconds, sub_nanos) =
            self.wait_seconds_for_duration(from, required)?;
        if wait_secs == 0 {
            Some(Duration::zero())
        } else {
            Some(Self::duration_from_secs(wait_secs - sub_seconds, sub_nanos))
        }
    }

    /// Shared duration search: returns `(wait_seconds, sub_seconds, sub_nanos)`, where
    /// `wait_seconds == 0` means "start now". Pure function of the successor table.
    #[inline(always)]
    fn wait_seconds_for_duration<Tz: TimeZone>(
        &self,
        from: &DateTime<Tz>,
        required: Duration,
    ) -> Option<(i64, i64, i64)> {
        let flags = self.wmeta & FLAG_MASK;
        if flags == FLAG_EMPTY {
            return None;
        }
        if flags == FLAG_ALWAYS_OPEN {
            return Some((0, 0, 0));
        }
        let req_secs = required.num_seconds();
        let req_sub = required.subsec_nanos() as i64;
        let week_secs = (MINUTES_PER_WEEK * 60) as i64;
        // Matching the original checked-multiply behavior: zero, negative or
        // overflowing durations start now, and durations over a week return None.
        // The 1..=week_secs range (and sub-second positives) is the hot case; its
        // nanosecond form is only materialized when an open run is actually checked.
        // `req_secs.wrapping_sub(1) < week_secs` matches exactly `1..=week_secs`, so
        // the hot range takes a single unsigned compare and the rest (zero, negative,
        // over-a-week) shares the cold validation below.
        if !(req_secs as u64).wrapping_sub(1) < week_secs as u64 {
            if req_secs <= 0 {
                if req_secs < 0 || req_sub <= 0 {
                    return Some((0, 0, 0));
                }
            } else {
                const MAX_WHOLE_SECS: i64 = i64::MAX / 1_000_000_000;
                if req_secs > MAX_WHOLE_SECS {
                    return Some((0, 0, 0));
                }
                match (req_secs * 1_000_000_000).checked_add(req_sub) {
                    Some(n) if n > 0 => return None,
                    _ => return Some((0, 0, 0)),
                }
            }
        }

        let (t, sub_seconds, sub_nanos) = Self::week_minute_and_sub_seconds(from);
        let p = self.succ.load(Ordering::Acquire);
        let succ = if p.is_null() {
            return self.wait_seconds_cold(t, sub_seconds, sub_nanos, req_secs, req_sub);
        } else {
            unsafe { std::slice::from_raw_parts(p.cast::<u64>(), MINUTES_PER_WEEK) }
        };
        self.wait_seconds_with_table(succ, t, sub_seconds, sub_nanos, req_secs, req_sub)
    }

    #[inline(always)]
    fn wait_seconds_with_table(
        &self,
        succ: &[u64],
        t: usize,
        sub_seconds: i64,
        sub_nanos: i64,
        req_secs: i64,
        req_sub: i64,
    ) -> Option<(i64, i64, i64)> {
        let e = unsafe { *succ.get_unchecked(t) };
        let dist_secs = (e & SEC_MASK) as i64;
        let open = e & OPEN_FLAG != 0;

        if open {
            let rem_secs = dist_secs - sub_seconds;
            // Exact comparison of `rem_secs - sub_nanos/1e9` against
            // `req_secs + req_sub/1e9`; whole-second inputs skip the scaling.
            let fits = if req_sub == 0 && sub_nanos == 0 {
                rem_secs >= req_secs
            } else {
                rem_secs * 1_000_000_000 - (req_secs * 1_000_000_000 + req_sub) >= sub_nanos
            };
            if fits {
                return Some((0, sub_seconds, sub_nanos));
            }
        }
        // First candidate window start after the current open run (or the next start
        // when closed), with its full effective length, both packed in this entry.
        let (wait_secs, next_len_secs) = if open {
            (
                ((e >> NEXT_START_SHIFT) & SEC_MASK) as i64,
                ((e >> NEXT_LEN_SHIFT) & SEC_MASK) as i64,
            )
        } else {
            (
                dist_secs,
                ((e >> NEXT_LEN_SHIFT) & SEC_MASK) as i64,
            )
        };
        if next_len_secs > req_secs || (next_len_secs == req_secs && req_sub == 0) {
            return Some((wait_secs, sub_seconds, sub_nanos));
        }

        // Walk the remaining window starts (at most one full week's worth).
        let n = self.windows.as_slice(self.wmeta).len();
        let mut candidate = Self::wrap_add(t, (wait_secs / 60) as usize);
        for _ in 1..n {
            let step = (((unsafe { *succ.get_unchecked(candidate) } >> NEXT_START_SHIFT)
                & SEC_MASK)
                / 60) as usize;
            candidate = Self::wrap_add(candidate, step);
            let len_secs = (unsafe { *succ.get_unchecked(candidate) } & SEC_MASK) as i64;
            if len_secs > req_secs || (len_secs == req_secs && req_sub == 0) {
                let total = candidate - t
                    + (MINUTES_PER_WEEK
                        & 0usize.wrapping_sub((candidate <= t) as usize));
                return Some((total as i64 * 60, sub_seconds, sub_nanos));
            }
        }
        None
    }

    #[cold]
    #[inline(never)]
    fn wait_seconds_cold(
        &self,
        t: usize,
        sub_seconds: i64,
        sub_nanos: i64,
        req_secs: i64,
        req_sub: i64,
    ) -> Option<(i64, i64, i64)> {
        if self.defer_first_table(STATE_TABLE_USED) {
            return self.wait_seconds_windows(t, sub_seconds, sub_nanos, req_secs, req_sub);
        }
        let succ = self.init_succ_table();
        self.wait_seconds_with_table(succ, t, sub_seconds, sub_nanos, req_secs, req_sub)
    }

    /// Reference-equivalent window scan used on the first query of an owned payload.
    fn wait_seconds_windows(
        &self,
        t: usize,
        sub_seconds: i64,
        sub_nanos: i64,
        req_secs: i64,
        req_sub: i64,
    ) -> Option<(i64, i64, i64)> {
        let w = self.windows.as_slice(self.wmeta);
        let n = w.len();
        let week = MINUTES_PER_WEEK;
        let wrap = n >= 2 && w[n - 1].end as usize == week && w[0].start == 0;
        let req_minutes = ((req_secs + 59 + i64::from(req_sub > 0)) / 60) as usize;
        let eff_end = |i: usize| -> usize {
            if wrap && i == n - 1 {
                week + w[0].end as usize
            } else {
                w[i].end as usize
            }
        };
        let mut start_idx = 0;
        while start_idx < n && w[start_idx].end as usize <= t {
            start_idx += 1;
        }
        for i in start_idx..n {
            let st = w[i].start as usize;
            let ee = eff_end(i);
            if t >= st {
                let rem_secs = (ee - t) as i64 * 60 - sub_seconds;
                let fits = if req_sub == 0 && sub_nanos == 0 {
                    rem_secs >= req_secs
                } else {
                    rem_secs * 1_000_000_000 - (req_secs * 1_000_000_000 + req_sub)
                        >= sub_nanos
                };
                if fits {
                    return Some((0, sub_seconds, sub_nanos));
                }
            } else if ee - st >= req_minutes {
                return Some(((st - t) as i64 * 60, sub_seconds, sub_nanos));
            }
        }
        for i in 0..n {
            let st = w[i].start as usize;
            let ee = eff_end(i);
            if ee - st >= req_minutes {
                let wait = (week - t) + st;
                return Some((wait as i64 * 60, sub_seconds, sub_nanos));
            }
        }
        None
    }

    #[inline(always)]
    fn wrap_add(a: usize, b: usize) -> usize {
        let s = a + b;
        s - (MINUTES_PER_WEEK & 0usize.wrapping_sub((s >= MINUTES_PER_WEEK) as usize))
    }

    /// Returns the exact timestamp when a job of duration `duration` can start.
    #[inline(always)]
    pub fn when<Tz: TimeZone>(&self, from: &DateTime<Tz>, duration: Duration) -> Option<DateTime<Tz>> {
        let (wait_secs, sub_seconds, _sub_nanos) =
            self.wait_seconds_for_duration(from, duration)?;
        if wait_secs == 0 {
            Some(from.clone())
        } else {
            Self::add_seconds_fast(from, wait_secs - sub_seconds)
        }
    }

    /// Returns the end timestamp of the current open shift.
    #[inline(always)]
    pub fn get_current_shift_end<Tz: TimeZone>(&self, dt: &DateTime<Tz>) -> Option<DateTime<Tz>> {
        let flags = self.wmeta & FLAG_MASK;
        if flags != 0 {
            return if flags == FLAG_ALWAYS_OPEN {
                Some(dt.clone() + Duration::weeks(52))
            } else {
                None
            };
        }

        let (t, sub_seconds, _sub_nanos) = Self::week_minute_and_sub_seconds(dt);
        let e = self.entry_at(t);
        if e & OPEN_FLAG == 0 {
            return None;
        }
        Self::add_seconds_fast(dt, (e & SEC_MASK) as i64 - sub_seconds)
    }

    /// Returns (is_currently_open, duration_until_next_state_change).
    #[inline(always)]
    pub fn next_dur<Tz: TimeZone>(&self, dt: &DateTime<Tz>) -> (bool, Duration) {
        let flags = self.wmeta & FLAG_MASK;
        if flags != 0 {
            return if flags == FLAG_ALWAYS_OPEN {
                (true, Duration::days(365))
            } else {
                (false, Duration::zero())
            };
        }

        let (t, sub_seconds, sub_nanos) = Self::week_minute_and_sub_seconds(dt);
        let e = self.entry_at(t);
        let open = e & OPEN_FLAG != 0;
        (open, Self::duration_from_secs((e & SEC_MASK) as i64 - sub_seconds, sub_nanos))
    }

    /// Returns (is_currently_open, next_transition_timestamp).
    #[inline(always)]
    pub fn next_date<Tz: TimeZone>(&self, dt: &DateTime<Tz>) -> (bool, DateTime<Tz>) {
        let flags = self.wmeta & FLAG_MASK;
        if flags != 0 {
            return if flags == FLAG_ALWAYS_OPEN {
                (true, dt.clone() + Duration::days(365))
            } else {
                (false, dt.clone())
            };
        }

        let (t, sub_seconds, _sub_nanos) = Self::week_minute_and_sub_seconds(dt);
        let e = self.entry_at(t);
        let open = e & OPEN_FLAG != 0;
        let next_dt = Self::add_seconds_fast(dt, (e & SEC_MASK) as i64 - sub_seconds)
            .unwrap_or_else(|| dt.clone());
        (open, next_dt)
    }

    /// `(is_open, minutes_to_next_state_change)` from the window list; reference scan.
    fn next_state_windows(w: &[TimeWindow], t: usize) -> (bool, usize) {
        let n = w.len();
        let mut idx = 0;
        while idx < n && w[idx].end as usize <= t {
            idx += 1;
        }
        if idx < n {
            if w[idx].start as usize <= t {
                let mut diff = w[idx].end as usize - t;
                if idx == n - 1
                    && w[idx].end as usize == MINUTES_PER_WEEK
                    && w[0].start == 0
                {
                    diff = (MINUTES_PER_WEEK - t) + w[0].end as usize;
                }
                (true, diff)
            } else {
                (false, w[idx].start as usize - t)
            }
        } else {
            (false, (MINUTES_PER_WEEK - t) + w[0].start as usize)
        }
    }

    /// Fast timezone-aware transition construction: adds `base_secs` whole seconds
    /// (already offset by the query instant's sub-minute remainder) to `from`'s UTC
    /// datetime. The target's nanosecond field is zero.
    #[inline(always)]
    fn add_seconds_fast<Tz: TimeZone>(
        from: &DateTime<Tz>,
        base_secs: i64,
    ) -> Option<DateTime<Tz>> {
        let naive = from.naive_utc();
        let time = naive.time();
        debug_assert!(base_secs >= 1 && base_secs <= (MINUTES_PER_WEEK * 60) as i64);
        // `base_secs` is a positive wait of at most one week, so `tod + base_secs`
        // stays positive and fits in `u32`.
        let secs = time.num_seconds_from_midnight() + base_secs as u32;
        let date = naive.date();
        if secs < 86_400 {
            // The wait lands before midnight, so no day carry or date arithmetic
            // is needed; most schedule lookups stay on the source date.
            let new_time =
                unsafe { NaiveTime::from_num_seconds_from_midnight_opt(secs, 0).unwrap_unchecked() };
            let new_naive = NaiveDateTime::new(date, new_time);
            return Some(from.timezone().from_utc_datetime(&new_naive));
        }
        let carry = secs / 86_400;
        let tod = secs - carry * 86_400;
        let new_date = match carry {
            0 => date,
            1 => date.succ_opt()?,
            _ => {
                // Every wait is bounded by one week, so `carry <= 7`.
                let mut d = date;
                for _ in 0..carry {
                    d = d.succ_opt()?;
                }
                d
            }
        };
        // `tod < 86_400` and the nanosecond field is zero.
        let new_time =
            unsafe { NaiveTime::from_num_seconds_from_midnight_opt(tod, 0).unwrap_unchecked() };
        let new_naive = NaiveDateTime::new(new_date, new_time);
        Some(from.timezone().from_utc_datetime(&new_naive))
    }

    /// Week-minute base (`weekday * 1440`) for a date after 1970, reusing the previous
    /// date's decomposition when the calendar date is unchanged. The `(year, ordinal)`
    /// key uniquely identifies a Gregorian date for all chrono years.
    #[inline(always)]
    fn cached_day_base(date: chrono::NaiveDate, year: i32) -> usize {
        let key = ((year as u64) << 9) | date.ordinal() as u64;
        let packed = DAY_BASE_CACHE.load(Ordering::Relaxed);
        if packed >> 16 == key {
            return (packed & 0xffff) as usize;
        }
        let base = date.weekday().num_days_from_monday() as usize * 1440;
        DAY_BASE_CACHE.store((key << 16) | base as u64, Ordering::Relaxed);
        base
    }

    /// Week-minute for `dt`; same calendar/offset rules as
    /// [`week_minute_and_sub_seconds`] without materializing the sub-minute parts.
    #[inline(always)]
    fn week_minute<Tz: TimeZone>(dt: &DateTime<Tz>) -> usize {
        let naive = dt.naive_utc();
        let date = naive.date();
        let year = date.year();
        if year <= 1970 {
            return Self::legacy_week_minute_and_sub_seconds(dt).0;
        }
        let tod = naive.time().num_seconds_from_midnight();
        let base = Self::cached_day_base(date, year);
        let offset = dt.offset().fix().local_minus_utc();
        if offset == 0 {
            return base + (tod / 60) as usize;
        }
        let mut local_tod = tod as i64 + offset as i64;
        let mut base = base as i64;
        if local_tod < 0 {
            local_tod += 86_400;
            base -= 1440;
            if base < 0 {
                base += MINUTES_PER_WEEK as i64;
            }
        } else if local_tod >= 86_400 {
            local_tod -= 86_400;
            base += 1440;
            if base >= MINUTES_PER_WEEK as i64 {
                base -= MINUTES_PER_WEEK as i64;
            }
        }
        base as usize + (local_tod / 60) as usize
    }

    /// Week-minute plus sub-minute seconds for `dt`, using its local weekday and
    /// time-of-day instead of a full epoch-day conversion. Falls back to the original
    /// epoch arithmetic for pre-1971 dates so behavior matches for negative epochs.
    #[inline(always)]
    fn week_minute_and_sub_seconds<Tz: TimeZone>(dt: &DateTime<Tz>) -> (usize, i64, i64) {
        let naive = dt.naive_utc();
        let date = naive.date();
        let year = date.year();
        if year <= 1970 {
            return Self::legacy_week_minute_and_sub_seconds(dt);
        }
        let time = naive.time();
        let offset = dt.offset().fix().local_minus_utc();
        let tod = time.num_seconds_from_midnight();
        let nanosecond = time.nanosecond();
        let base = Self::cached_day_base(date, year);
        // Zero-offset zones (UTC and any fixed zero offset) are the overwhelmingly common
        // case: skip the day-wrap fixups and use unsigned division for the minute split.
        if offset == 0 {
            let mins = tod / 60;
            return (
                base + mins as usize,
                (tod - mins * 60) as i64,
                nanosecond as i64,
            );
        }
        let mut local_tod = tod as i64 + offset as i64;
        let mut base = base as i64;
        if local_tod < 0 {
            local_tod += 86_400;
            base -= 1440;
            if base < 0 {
                base += MINUTES_PER_WEEK as i64;
            }
        } else if local_tod >= 86_400 {
            local_tod -= 86_400;
            base += 1440;
            if base >= MINUTES_PER_WEEK as i64 {
                base -= MINUTES_PER_WEEK as i64;
            }
        }
        let mins = (local_tod / 60) as usize;
        let week_min = base as usize + mins;
        let sub_seconds = local_tod - mins as i64 * 60;
        (week_min, sub_seconds, nanosecond as i64)
    }

    #[cold]
    #[inline(never)]
    fn legacy_week_minute_and_sub_seconds<Tz: TimeZone>(dt: &DateTime<Tz>) -> (usize, i64, i64) {
        let local_secs = dt.timestamp() + dt.offset().fix().local_minus_utc() as i64;
        let minutes = local_secs.div_euclid(60);
        let week_min = (minutes + 4320).rem_euclid(MINUTES_PER_WEEK as i64) as usize;
        let sub_seconds = local_secs.rem_euclid(60);
        (week_min, sub_seconds, dt.timestamp_subsec_nanos() as i64)
    }

    #[inline(always)]
    pub fn is_open_utc(&self, dt: &DateTime<chrono::Utc>) -> bool {
        self.is_open_week_min(Self::week_minute(dt))
    }

    #[inline(always)]
    fn get_week_minute_naive(weekday: Weekday, hour: u32, minute: u32) -> usize {
        let day_idx = weekday.num_days_from_monday() as usize; // Monday = 0 .. Sunday = 6
        day_idx * 1440 + (hour as usize) * 60 + (minute as usize)
    }

    /// Builds the per-minute open bitmask on first use and returns it.
    #[cold]
    #[inline(never)]
    fn init_bitmask(&self) -> &[u64] {
        let mut bm = vec![0u64; BITMASK_WORDS];
        for w in self.windows.as_slice(self.wmeta) {
            Self::apply_bit_range(&mut bm, w.start as usize, w.end as usize, true);
        }
        let boxed: Box<[u64; BITMASK_WORDS]> = bm.into_boxed_slice().try_into().unwrap();
        let ptr = Box::into_raw(boxed);
        match self.bitmask.compare_exchange(
            std::ptr::null_mut(),
            ptr,
            Ordering::Release,
            Ordering::Acquire,
        ) {
            Ok(_) => unsafe { std::slice::from_raw_parts(ptr.cast::<u64>(), BITMASK_WORDS) },
            Err(existing) => {
                unsafe { drop(Box::from_raw(ptr)) };
                unsafe { std::slice::from_raw_parts(existing.cast::<u64>(), BITMASK_WORDS) }
            }
        }
    }

    /// Lazily builds and returns the packed per-minute successor table.
    ///
    /// Builds the packed per-minute query table documented on [`OpenHoursInner::succ`].
    /// Every entry is a pure function of `windows`, including the week-boundary wrap for
    /// a run that ends at the week end while `windows[0]` starts at 0. Built on first
    /// query, so parse-only workloads never pay for it.
    #[cold]
    #[inline(never)]
    fn init_succ_table(&self) -> &[u64] {
        let boxed: Box<[u64; MINUTES_PER_WEEK]> = (|| {
            let week = MINUTES_PER_WEEK;
            let windows: &[TimeWindow] = self.windows.as_slice(self.wmeta);
            let n = windows.len();
            let mut tbl = vec![0u64; week];
            if n == 0 {
                return tbl.into_boxed_slice().try_into().unwrap();
            }
            let last_ends = windows[n - 1].end as usize == week;
            let first_zero = windows[0].start == 0;
            // A run ending at the week end wraps into the leading window. Always-open
            // schedules take the flag fast paths, so `n >= 2` holds for a real wrap.
            let wrap = n >= 2 && last_ends && first_zero;
            let eff_len_secs = |j: usize| -> u64 {
                let minutes = if wrap && j == n - 1 {
                    (week - windows[j].start as usize) + windows[0].end as usize
                } else {
                    windows[j].end as usize - windows[j].start as usize
                };
                minutes as u64 * 60
            };
            // Open minutes.
            for i in 0..n {
                let w = windows[i];
                let start = w.start as usize;
                let end = w.end as usize;
                let eff_end_abs = if wrap && i == n - 1 {
                    week + windows[0].end as usize
                } else {
                    end
                };
                let (next_idx, next_start_abs) = if wrap && i == n - 1 {
                    (1, week + windows[1].start as usize)
                } else if i + 1 < n {
                    (i + 1, windows[i + 1].start as usize)
                } else {
                    (0, week + windows[0].start as usize)
                };
                let next_bits = eff_len_secs(next_idx) << NEXT_LEN_SHIFT;
                for m in start..end {
                    let dist = (eff_end_abs - m) as u64 * 60;
                    let next_start = (next_start_abs - m) as u64 * 60;
                    tbl[m] = OPEN_FLAG
                        | dist
                        | (next_start << NEXT_START_SHIFT)
                        | next_bits;
                }
            }
            // Closed minutes between consecutive windows, and after the last one.
            for i in 0..n {
                let gap_start = windows[i].end as usize;
                let (gap_end, next_idx, next_abs) = if i + 1 < n {
                    (
                        windows[i + 1].start as usize,
                        i + 1,
                        windows[i + 1].start as usize,
                    )
                } else {
                    (week, 0, week + windows[0].start as usize)
                };
                let next_bits = eff_len_secs(next_idx) << NEXT_LEN_SHIFT;
                for m in gap_start..gap_end {
                    tbl[m] = ((next_abs - m) as u64 * 60) | next_bits;
                }
            }
            // Closed minutes before the first window (the part of the final gap that
            // crosses the week boundary).
            let first_start = windows[0].start as usize;
            if first_start > 0 {
                let next_bits = eff_len_secs(0) << NEXT_LEN_SHIFT;
                for m in 0..first_start {
                    tbl[m] = ((first_start - m) as u64 * 60) | next_bits;
                }
            }
            tbl.into_boxed_slice().try_into().unwrap()
        })();
        let ptr = Box::into_raw(boxed);
        match self.succ.compare_exchange(
            std::ptr::null_mut(),
            ptr,
            Ordering::Release,
            Ordering::Acquire,
        ) {
            Ok(_) => unsafe { std::slice::from_raw_parts(ptr.cast::<u64>(), MINUTES_PER_WEEK) },
            Err(existing) => {
                unsafe { drop(Box::from_raw(ptr)) };
                unsafe { std::slice::from_raw_parts(existing.cast::<u64>(), MINUTES_PER_WEEK) }
            }
        }
    }

    #[inline]
    fn parse_core(expression: &str) -> OpenHoursInner {
        if let Some(inner) = Self::parse_simple_whole(expression) {
            return inner;
        }
        Self::parse_core_general(expression)
    }

    /// General multi-rule parser: kept out of line so the simple single-window shape
    /// stays a small leaf path with no large stack frame or saved registers.
    #[inline(never)]
    fn parse_core_general(expression: &str) -> OpenHoursInner {
        // Apply each rule directly as union/subtraction of disjoint windows: the parse
        // cost scales with the number of rules/windows, never with MINUTES_PER_WEEK.
        let mut win_list = WindowBuf::new();
        let bytes = expression.as_bytes();
        let mut rule_start = 0;

        while rule_start < bytes.len() {
            let rule_end = Self::find_byte_swar(bytes, rule_start, b';');
            let rule_bytes = &bytes[rule_start..rule_end];
            rule_start = rule_end + 1;

            let trimmed = Self::trim_ascii_slice(rule_bytes);
            if trimmed.is_empty() {
                continue;
            }
            if Self::parse_simple_rule_fast(trimmed, &mut win_list) {
                continue;
            }

            let mut is_off = false;
            let mut day_mask = 0u8;
            let mut intervals = [(0u16, 0u16); 16];
            let mut num_intervals = 0usize;

            if !Self::parse_rule_tokens_fast(
                trimmed,
                &mut is_off,
                &mut day_mask,
                &mut intervals,
                &mut num_intervals,
            ) {
                continue;
            }

            if day_mask == 0 && num_intervals == 0 {
                continue;
            }
            if day_mask == 0 {
                day_mask = 0x7f;
            }
            if num_intervals == 0 {
                intervals[0] = (0, 1440);
                num_intervals = 1;
            }

            let mut dm = day_mask;
            while dm != 0 {
                let day = dm.trailing_zeros() as usize;
                dm &= dm - 1;
                let day_base = day * 1440;
                for &(start, end) in &intervals[..num_intervals] {
                    let (start, end) = (start as usize, end as usize);
                    let start_min = day_base + start;
                    let (lo, hi) = if end > 1440 {
                        (start_min, day_base + end)
                    } else if start > end {
                        (start_min, (day + 1) * 1440 + end)
                    } else {
                        (start_min, day_base + end)
                    };
                    win_list.apply_range(lo, hi, !is_off);
                }
            }
        }

        let (windows, mut wmeta) = win_list.finish();
        {
            let wslice = windows.as_slice(wmeta);
            if wslice.is_empty() {
                wmeta |= FLAG_EMPTY;
            } else if wslice.len() == 1
                && wslice[0].start == 0
                && wslice[0].end == MINUTES_PER_WEEK as u16
            {
                wmeta |= FLAG_ALWAYS_OPEN;
            }
        }
        OpenHoursInner {
            raw: RawStr::from_str(expression),
            windows,
            wmeta,
            bitmask: AtomicPtr::new(std::ptr::null_mut()),
            succ: AtomicPtr::new(std::ptr::null_mut()),
            state: AtomicU8::new(0),
        }
    }

    /// True when `bytes` can be placed verbatim between JSON string quotes: no
    /// double quote, backslash, or unescaped control character (U+0000..U+001F).
    #[inline]
    fn is_json_plain(bytes: &[u8]) -> bool {
        bytes
            .iter()
            .all(|&b| b >= 0x20 && b != b'"' && b != b'\\')
    }

    /// Sets or clears every bit in `[lo, hi)`; `hi <= MINUTES_PER_WEEK`.
    #[inline]
    fn apply_bit_range(bm: &mut [u64], lo: usize, hi: usize, value: bool) {
        if lo >= hi {
            return;
        }
        let first_word = lo >> 6;
        let last_word = (hi - 1) >> 6;
        if first_word == last_word {
            let mask = Self::bit_mask(lo & 63, hi - lo);
            if value {
                bm[first_word] |= mask;
            } else {
                bm[first_word] &= !mask;
            }
            return;
        }
        let head_mask = !0u64 << (lo & 63);
        if value {
            bm[first_word] |= head_mask;
        } else {
            bm[first_word] &= !head_mask;
        }
        for w in &mut bm[first_word + 1..last_word] {
            *w = if value { !0u64 } else { 0 };
        }
        let tail_mask = Self::bit_mask(0, ((hi - 1) & 63) + 1);
        if value {
            bm[last_word] |= tail_mask;
        } else {
            bm[last_word] &= !tail_mask;
        }
    }

    /// `len` consecutive bits starting at `offset` (offset + len <= 64).
    #[inline(always)]
    fn bit_mask(offset: usize, len: usize) -> u64 {
        if len == 64 {
            !0u64
        } else {
            ((1u64 << len) - 1) << offset
        }
    }

    /// Builds the `Duration` for `secs` whole seconds minus the sub-second fraction
    /// `sub_nanos` of the query instant.
    ///
    /// Equivalent to `Duration::nanoseconds(secs * 1e9 - sub_nanos)` for `secs >= 1`
    /// and `0 <= sub_nanos < 1e9`, but the seconds and nanoseconds are produced
    /// directly so no 64-bit division by `1e9` is needed.
    #[inline(always)]
    fn duration_from_secs(secs: i64, sub_nanos: i64) -> Duration {
        // Callers only pass a masked/table second distance (`<= 604800`) minus the
        // sub-minute remainder of a chrono timestamp (`0..60`), so the resulting
        // duration is always well inside `TimeDelta`'s range. Constructing it
        // directly avoids chrono's range-check branches on every point query.
        debug_assert!(secs >= 1);
        if sub_nanos == 0 {
            unsafe { Duration::new(secs, 0).unwrap_unchecked() }
        } else {
            let nanos = (1_000_000_000 - sub_nanos) as u32;
            unsafe { Duration::new(secs - 1, nanos).unwrap_unchecked() }
        }
    }

    /// ASCII-only trim for the parse hot path: `str::trim` uses Unicode
    /// whitespace tables and char-boundary handling, but OSM expressions are
    /// ASCII. Falls back to `str::trim` for any non-ASCII edge byte.
    #[inline(always)]
    fn trim_ascii_str(s: &str) -> &str {
        let b = s.as_bytes();
        let lo = b.first().copied().unwrap_or(0);
        let hi = b.last().copied().unwrap_or(0);
        if lo >= 0x80 || hi >= 0x80 {
            return s.trim();
        }
        if !lo.is_ascii_whitespace() && !hi.is_ascii_whitespace() {
            return s;
        }
        s.trim_ascii()
    }

    /// Finds the first occurrence of `needle` at or after `from` using SWAR word scans.
    #[inline(always)]
    fn find_byte_swar(bytes: &[u8], from: usize, needle: u8) -> usize {
        let n = bytes.len();
        let rep = (needle as u64) * 0x0101_0101_0101_0101;
        let mut i = from;
        while i + 8 <= n {
            let word = unsafe { (bytes.as_ptr().add(i) as *const u64).read_unaligned() } ^ rep;
            let zero = word.wrapping_sub(0x0101_0101_0101_0101)
                & !word
                & 0x8080_8080_8080_8080;
            if zero != 0 {
                return i + (zero.trailing_zeros() >> 3) as usize;
            }
            i += 8;
        }
        while i < n && bytes[i] != needle {
            i += 1;
        }
        i
    }

    #[inline(always)]
    fn trim_ascii_slice(bytes: &[u8]) -> &[u8] {
        let mut start = 0;
        while start < bytes.len() && bytes[start].is_ascii_whitespace() {
            start += 1;
        }
        let mut end = bytes.len();
        while end > start && bytes[end - 1].is_ascii_whitespace() {
            end -= 1;
        }
        &bytes[start..end]
    }

    /// Parses the dominant single-rule shape `Day[-Day] HH:MM-HH:MM` with a plain,
    /// non-wrapping same-day range. Returns `(day_mask, start_min, end_min)`; anything
    /// else (lists, `off`, `+`, overnight ranges, extra whitespace, ...) returns `None`
    /// so the caller can fall back to the general tokenizer.
    #[inline(always)]
    fn parse_simple_rule_tokens(rule: &[u8]) -> Option<(u8, usize, usize)> {
        // The simple shape is `Day[-Day] HH:MM-HH:MM`, so the only valid total
        // lengths are 14 (`Mo 08:00-18:00`) and 17 (`Mo-Fr 08:00-18:00`) with
        // the space at a fixed index. Rejecting every other length up front avoids
        // a delimiter scan on the hot single-rule path.
        let (d1, mut d2, time) = match rule.len() {
            14 if rule[2] == b' ' => {
                let d = Self::parse_day_pair(rule[0], rule[1])?;
                (d, d, &rule[3..])
            }
            17 if rule[5] == b' ' && rule[2] == b'-' => (
                Self::parse_day_pair(rule[0], rule[1])?,
                Self::parse_day_pair(rule[3], rule[4])?,
                &rule[6..],
            ),
            _ => return None,
        };
        if time[5] != b'-' {
            return None;
        }
        let start = Self::parse_hhmm5(&time[..5])?;
        let end = Self::parse_hhmm5(&time[6..])?;
        if start >= end || end > 1440 {
            return None;
        }
        if d2 < d1 {
            d2 += 7;
        }
        Some((Self::day_range_mask(d1, d2), start, end))
    }

    /// Applies a simple single-rule shape into the general window list.
    #[inline]
    fn parse_simple_rule_fast(rule: &[u8], win_list: &mut WindowBuf) -> bool {
        let Some((mask, start, end)) = Self::parse_simple_rule_tokens(rule) else {
            return false;
        };
        let mut dm = mask;
        while dm != 0 {
            let day = dm.trailing_zeros() as usize;
            dm &= dm - 1;
            let day_base = day * 1440;
            win_list.add_range(day_base + start, day_base + end);
        }
        true
    }

    /// Writes a validated single-rule payload directly into `dst` so both the cached
    /// and owned parse paths avoid staging a week-size struct through the stack.
    #[inline(always)]
    unsafe fn fill_simple_whole(
        dst: *mut OpenHoursInner,
        expression: &str,
        mask: u8,
        start: usize,
        end: usize,
    ) {
        debug_assert!(POPCOUNT7[mask as usize] as usize <= INLINE_WINDOWS);
        // `Windows` starts with its inline payload union at offset 0 and align 2.
        let data = std::ptr::addr_of_mut!((*dst).windows).cast::<TimeWindow>();
        let mut n = 0usize;
        let mut dm = mask;
        if start == 0 && end == 1440 {
            // Whole-day ranges merge across adjacent weekdays.
            while dm != 0 {
                let day = dm.trailing_zeros() as usize;
                dm &= dm - 1;
                let l = (day * 1440) as u16;
                let h = l + 1440;
                if n > 0 && unsafe { (*data.add(n - 1)).end } == l {
                    unsafe { (*data.add(n - 1)).end = h };
                } else {
                    unsafe { data.add(n).write(TimeWindow { start: l, end: h }) };
                    n += 1;
                }
            }
        } else {
            while dm != 0 {
                let day = dm.trailing_zeros() as usize;
                dm &= dm - 1;
                unsafe {
                    data.add(n).write(TimeWindow {
                        start: (day * 1440 + start) as u16,
                        end: (day * 1440 + end) as u16,
                    })
                };
                n += 1;
            }
        }
        debug_assert!(n <= INLINE_WINDOWS);
        let mut wmeta = n as u8;
        if n == 1 && unsafe { (*data).start == 0 && (*data).end == MINUTES_PER_WEEK as u16 } {
            wmeta |= FLAG_ALWAYS_OPEN;
        }
        unsafe {
            Self::write_raw(std::ptr::addr_of_mut!((*dst).raw), expression);
            std::ptr::write(std::ptr::addr_of_mut!((*dst).wmeta), wmeta);
            std::ptr::write(std::ptr::addr_of_mut!((*dst).state), AtomicU8::new(0));
            std::ptr::write(
                std::ptr::addr_of_mut!((*dst).bitmask),
                AtomicPtr::new(std::ptr::null_mut()),
            );
            std::ptr::write(
                std::ptr::addr_of_mut!((*dst).succ),
                AtomicPtr::new(std::ptr::null_mut()),
            );
        }
    }

    /// Initializes `dst` in place (same layout as [`RawStr::from_str`]).
    #[inline(always)]
    unsafe fn write_raw(dst: *mut RawStr, s: &str) {
        let n = s.len();
        unsafe {
            let data = std::ptr::addr_of_mut!((*dst).data).cast::<u8>();
            if n == INLINE_RAW {
                // The 17-byte payload plus the trailing tag covers the whole
                // fixed-size byte array, so no pre-zeroing store is needed.
                RawStr::copy_inline(data, s.as_ptr(), INLINE_RAW);
                *data.add(INLINE_RAW) = INLINE_RAW as u8;
            } else if n < INLINE_RAW {
                // Keep the full fixed-size byte array initialized for validity.
                (data as *mut u128).write_unaligned(0);
                (data.add(16) as *mut u16).write_unaligned(0);
                if n > 0 {
                    RawStr::copy_inline(data, s.as_ptr(), n);
                }
                *data.add(INLINE_RAW) = n as u8;
            } else {
                let ptr = Box::into_raw(Box::<str>::from(s)) as *mut u8;
                (data as *mut usize).write_unaligned(ptr as usize);
                (data.add(8) as *mut usize).write_unaligned(n);
                *data.add(INLINE_RAW) = RAW_HEAP;
                *data.add(INLINE_RAW + 1) = 0;
            }
        }
    }

    /// Whole-expression fast path for a single simple rule whose merged windows fit
    /// inline. Builds the payload directly, skipping the generic parse buffers.
    #[inline(always)]
    fn parse_simple_whole(expression: &str) -> Option<OpenHoursInner> {
        let (mask, start, end) = Self::parse_simple_rule_tokens(expression.as_bytes())?;
        if POPCOUNT7[mask as usize] as usize > INLINE_WINDOWS {
            return None;
        }
        let mut uninit = std::mem::MaybeUninit::<OpenHoursInner>::uninit();
        unsafe {
            Self::fill_simple_whole(uninit.as_mut_ptr(), expression, mask, start, end);
            Some(uninit.assume_init())
        }
    }

    fn parse_rule_tokens_fast(
        rule: &[u8],
        is_off: &mut bool,
        day_mask: &mut u8,
        intervals: &mut [(u16, u16); 16],
        num_intervals: &mut usize,
    ) -> bool {
        let mut i = 0;
        while i < rule.len() {
            while i < rule.len() && rule[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= rule.len() {
                break;
            }
            let start = i;
            while i < rule.len() && !rule[i].is_ascii_whitespace() {
                i += 1;
            }
            let token = &rule[start..i];
            if token.is_empty() {
                continue;
            }

            if token.eq_ignore_ascii_case(b"off") || token.eq_ignore_ascii_case(b"closed") {
                *is_off = true;
                continue;
            }
            if token.eq_ignore_ascii_case(b"open") || token == b"24/7" {
                if *num_intervals < 16 {
                    intervals[*num_intervals] = (0, 1440);
                    *num_intervals += 1;
                }
                continue;
            }

            let first_char = token[0];
            if first_char.is_ascii_digit() || first_char == b'+' {
                if !Self::parse_time_intervals_fast(token, intervals, num_intervals) {
                    return false;
                }
            } else if first_char.is_ascii_alphabetic() {
                // Accept the compact `We22:00-02:00` day+time form by splitting
                // at the first digit when the prefix is a valid weekday token.
                if let Some(split) = token.iter().position(|b| b.is_ascii_digit()) {
                    if split > 0
                        && Self::parse_days_fast(&token[..split], day_mask)
                    {
                        if !Self::parse_time_intervals_fast(&token[split..], intervals, num_intervals) {
                            return false;
                        }
                        continue;
                    }
                }
                if !Self::parse_days_fast(token, day_mask) {
                    return false;
                }
            } else {
                return false;
            }
        }
        true
    }

    fn parse_days_fast(token: &[u8], day_mask: &mut u8) -> bool {
        for part in token.split(|&b| b == b',') {
            let p = Self::trim_ascii_slice(part);
            if p.is_empty() {
                continue;
            }

            if let Some(dash_idx) = p.iter().position(|&b| b == b'-') {
                let d1_str = &p[..dash_idx];
                let d2_str = &p[dash_idx + 1..];
                if let (Some(d1), Some(mut d2)) =
                    (Self::parse_day_fast(d1_str), Self::parse_day_fast(d2_str))
                {
                    if d2 < d1 {
                        d2 += 7;
                    }
                    *day_mask |= Self::day_range_mask(d1, d2);
                } else {
                    return false;
                }
            } else if let Some(d) = Self::parse_day_fast(p) {
                *day_mask |= 1 << d;
            } else {
                return false;
            }
        }
        true
    }

    #[inline(always)]
    fn parse_day_fast(day: &[u8]) -> Option<usize> {
        let trimmed = Self::trim_ascii_slice(day);
        if trimmed.len() < 2 {
            return None;
        }
        Self::parse_day_pair(trimmed[0], trimmed[1])
    }

    /// Mask of weekday bits covered by the inclusive day range `d1..=d2`, where `d1`
    /// is in `0..7` and a wrapped range has already been extended by 7 (`d2 <= 12`).
    #[inline(always)]
    fn day_range_mask(d1: usize, d2: usize) -> u8 {
        let bits = ((1u16 << (d2 - d1 + 1)) - 1) << d1;
        ((bits | (bits >> 7)) & 0x7f) as u8
    }

    #[inline(always)]
    fn parse_day_pair(b0: u8, b1: u8) -> Option<usize> {
        let i0 = (b0 | 0x20).wrapping_sub(b'a');
        let i1 = (b1 | 0x20).wrapping_sub(b'a');
        // Both indices are below 32 iff every bit >= 32 is clear in both.
        if (i0 | i1) < 32 {
            let v = DAY_PAIR[((i0 as usize) << 5) | i1 as usize];
            if v < 7 {
                return Some(v as usize);
            }
        }
        None
    }

    fn parse_time_intervals_fast(
        token: &[u8],
        intervals: &mut [(u16, u16); 16],
        num_intervals: &mut usize,
    ) -> bool {
        for part in token.split(|&b| b == b',') {
            let p = Self::trim_ascii_slice(part);
            if p.is_empty() {
                continue;
            }

            if p.ends_with(b"+") {
                if let Some(start) = Self::parse_minute_of_day_fast(&p[..p.len() - 1]) {
                    if *num_intervals < 16 {
                        intervals[*num_intervals] = (start as u16, 1440);
                        *num_intervals += 1;
                    }
                } else {
                    return false;
                }
            } else if let Some(dash_idx) = p.iter().position(|&b| b == b'-') {
                let start_str = &p[..dash_idx];
                let end_str = &p[dash_idx + 1..];
                if let (Some(start), Some(mut end)) = (
                    Self::parse_minute_of_day_fast(start_str),
                    Self::parse_minute_of_day_fast(end_str),
                ) {
                    if end == 0 || end < start {
                        end += 1440;
                    }
                    if *num_intervals < 16 {
                        intervals[*num_intervals] = (start as u16, end as u16);
                        *num_intervals += 1;
                    }
                } else {
                    return false;
                }
            } else {
                return false;
            }
        }
        true
    }

    #[inline(always)]
    fn parse_minute_of_day_fast(time: &[u8]) -> Option<usize> {
        let trimmed = Self::trim_ascii_slice(time);
        if let Some(v) = Self::parse_hhmm5(trimmed) {
            return Some(v);
        }
        let colon_idx = trimmed.iter().position(|&b| b == b':')?;
        let h = Self::parse_u32_fast(&trimmed[..colon_idx])? as usize;
        let m = Self::parse_u32_fast(&trimmed[colon_idx + 1..])? as usize;
        if h < 24 || (h == 24 && m == 0) {
            Some(h * 60 + m)
        } else {
            None
        }
    }

    /// Parses exactly five bytes in the `HH:MM` form.
    #[inline(always)]
    fn parse_hhmm5(time: &[u8]) -> Option<usize> {
        let [h1, h2, _, m1, m2] = time else {
            return None;
        };
        if time[2] != b':' {
            return None;
        }
        let h1 = h1.wrapping_sub(b'0');
        let h2 = h2.wrapping_sub(b'0');
        let m1 = m1.wrapping_sub(b'0');
        let m2 = m2.wrapping_sub(b'0');
        if h1 > 9 || h2 > 9 || m1 > 9 || m2 > 9 {
            return None;
        }
        let h = (h1 * 10 + h2) as usize;
        let m = (m1 * 10 + m2) as usize;
        if h < 24 || (h == 24 && m == 0) {
            Some(h * 60 + m)
        } else {
            None
        }
    }

    #[inline(always)]
    fn parse_u32_fast(bytes: &[u8]) -> Option<u32> {
        let trimmed = Self::trim_ascii_slice(bytes);
        if trimmed.is_empty() {
            return None;
        }
        let mut val = 0u32;
        for &b in trimmed {
            if !b.is_ascii_digit() {
                return None;
            }
            val = val * 10 + (b - b'0') as u32;
        }
        Some(val)
    }
}

impl FromStr for OpenHours {
    type Err = std::convert::Infallible;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::parse_uncached(s))

    }
}

impl fmt::Display for OpenHours {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.raw.as_str())
    }
}

impl Serialize for OpenHours {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.raw.as_str())
    }
}

impl<'de> Deserialize<'de> for OpenHours {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct OpenHoursVisitor;

        impl<'de> Visitor<'de> for OpenHoursVisitor {
            type Value = OpenHours;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a valid opening_hours string")
            }

            fn visit_str<E>(self, value: &str) -> Result<OpenHours, E>
            where
                E: de::Error,
            {
                Ok(OpenHours::parse_owned(value))
            }

            fn visit_borrowed_str<E>(self, value: &'de str) -> Result<OpenHours, E>
            where
                E: de::Error,
            {
                // serde_json hands a borrowed `&'de str` for an unescaped JSON string;
                // decode it through the same cache-backed, refcount-free interning path.
                Ok(OpenHours::parse_owned(value))
            }
        }

        deserializer.deserialize_str(OpenHoursVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    fn monday_midnight() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 5, 18, 0, 0, 0).unwrap()
    }

    #[test]
    fn test_always_open() {
        let oh = OpenHours::parse("24/7");
        let start = monday_midnight();
        assert!(oh.is_always_open());
        assert!(oh.is_open(&start));
        assert_eq!(oh.get_time_to_open(&start), Some(Duration::zero()));
    }

    #[test]
    fn test_empty_schedule() {
        let oh = OpenHours::parse("");
        let start = monday_midnight();
        assert!(oh.is_empty());
        assert!(!oh.is_open(&start));
        assert_eq!(oh.get_time_to_open(&start), None);
        assert_eq!(oh.get_current_shift_end(&start), None);
    }

    #[test]
    fn test_simple_shift() {
        let oh = OpenHours::parse("Mo 08:00-18:00");
        let start = monday_midnight();
        assert!(!oh.is_open(&(start + Duration::hours(7))));
        assert!(oh.is_open(&(start + Duration::hours(8))));
        assert!(oh.is_open(&(start + Duration::hours(12))));
        assert!(oh.is_open(&(start + Duration::hours(17) + Duration::minutes(59))));
        assert!(!oh.is_open(&(start + Duration::hours(18))));
    }

    #[test]
    fn test_multi_day_and_split_shifts() {
        let oh = OpenHours::parse("Mo-Fr 08:00-12:00, 13:00-17:00; Sa 08:00-12:00");
        let start = monday_midnight();

        assert!(oh.is_open(&(start + Duration::hours(10))));
        assert!(!oh.is_open(&(start + Duration::hours(12) + Duration::minutes(30))));
        assert!(oh.is_open(&(start + Duration::hours(14))));
        assert!(oh.is_open(&(start + Duration::days(5) + Duration::hours(10))));
        assert!(!oh.is_open(&(start + Duration::days(5) + Duration::hours(14))));
        assert!(!oh.is_open(&(start + Duration::days(6) + Duration::hours(10))));
    }

    #[test]
    fn test_overnight_shifts() {
        let oh = OpenHours::parse("Mo 22:00-04:00");
        let start = monday_midnight();
        assert!(oh.is_open(&(start + Duration::hours(23))));
        assert!(oh.is_open(&(start + Duration::days(1) + Duration::hours(2))));
        assert!(!oh.is_open(&(start + Duration::days(1) + Duration::hours(5))));

        let sunday_oh = OpenHours::parse("Su 22:00-04:00");
        assert!(oh.is_open(&(start + Duration::hours(23))));
        assert!(sunday_oh.is_open(&(start + Duration::days(6) + Duration::hours(23))));
        assert!(sunday_oh.is_open(&(start + Duration::hours(2))));
        assert!(!sunday_oh.is_open(&(start + Duration::hours(5))));
    }

    #[test]
    fn test_off_exclusion() {
        let oh = OpenHours::parse("Mo-Su 00:00-24:00; Tu 12:00-13:00 off");
        let start = monday_midnight();
        assert!(oh.is_open(&(start + Duration::days(1) + Duration::hours(11))));
        assert!(!oh.is_open(&(start + Duration::days(1) + Duration::hours(12) + Duration::minutes(30))));
        assert!(oh.is_open(&(start + Duration::days(1) + Duration::hours(14))));
    }

    #[test]
    fn test_current_shift_end() {
        let oh = OpenHours::parse("Mo-Fr 08:00-12:00, 13:00-17:00");
        let start = monday_midnight();
        assert_eq!(
            oh.get_current_shift_end(&(start + Duration::hours(10))),
            Some(start + Duration::hours(12))
        );
        assert_eq!(
            oh.get_current_shift_end(&(start + Duration::hours(12) + Duration::minutes(30))),
            None
        );
    }

    #[test]
    fn test_get_time_to_open() {
        let oh = OpenHours::parse("Mo-Fr 08:00-12:00, 13:00-17:00");
        let start = monday_midnight();
        assert_eq!(
            oh.get_time_to_open(&(start + Duration::hours(6))),
            Some(Duration::hours(2))
        );
        assert_eq!(
            oh.get_time_to_open(&(start + Duration::hours(12) + Duration::minutes(30))),
            Some(Duration::minutes(30))
        );
        assert_eq!(
            oh.get_time_to_open(&(start + Duration::hours(10))),
            Some(Duration::zero())
        );
    }

    #[test]
    fn test_get_time_to_open_for_duration() {
        let oh = OpenHours::parse("Mo 08:00-10:00, 11:00-17:00");
        let start = monday_midnight();
        let wait = oh.get_time_to_open_for_duration(&(start + Duration::hours(9)), Duration::hours(4));
        assert_eq!(wait, Some(Duration::hours(2)));

        let when = oh.when(&(start + Duration::hours(9)), Duration::hours(4));
        assert_eq!(when, Some(start + Duration::hours(11)));
    }

    #[test]
    fn test_next_dur_and_next_date() {
        let oh = OpenHours::parse("Mo 08:00-18:00");
        let start = monday_midnight();
        let (is_open, dur) = oh.next_dur(&(start + Duration::hours(10)));
        assert!(is_open);
        assert_eq!(dur, Duration::hours(8));

        let (is_open_next, next_date) = oh.next_date(&(start + Duration::hours(10)));
        assert!(is_open_next);
        assert_eq!(next_date, start + Duration::hours(18));
    }

    #[test]
    fn test_interned_key_encoding() {
        let long = "Mo-Fr 08:00-12:00, 13:00-17:00; Sa,Su 10:00-14:00; PH off";
        let (_data, entry) = Interned::alloc(long, std::ptr::null(), std::ptr::null());
        unsafe {
            assert!(Interned::key_eq(entry, long.as_bytes()));
            assert!(!Interned::key_eq(entry, b"Mo-Fr 08:00-12:00"));
            assert!(Interned::is_json_plain(entry));
        }

        let inline = "Mo-Fr 08:00-12:00";
        let (_data, entry) = Interned::alloc(inline, std::ptr::null(), std::ptr::null());
        unsafe {
            assert!(Interned::key_eq(entry, inline.as_bytes()));
            assert!(!Interned::key_eq(entry, b"Mo-Fr 08:00-13:00"));
            assert!(Interned::is_json_plain(entry));
        }
    }

    #[test]
    fn test_cached_day_base_transitions() {
        let dates = [
            (1971, 1, 1),
            (1971, 1, 2),
            (2000, 2, 29),
            (2000, 3, 1),
            (2024, 12, 31),
            (2025, 1, 1),
            (2026, 5, 18),
            (2026, 5, 19),
        ];
        for (y, m, d) in dates {
            let date = chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap();
            let expected = date.weekday().num_days_from_monday() as usize * 1440;
            assert_eq!(OpenHours::cached_day_base(date, date.year()), expected);
            assert_eq!(OpenHours::cached_day_base(date, date.year()), expected);
        }
    }

    #[test]
    fn test_long_expression_cache_roundtrip() {
        let long = "Mo-Fr 08:00-12:00, 13:00-17:00; Sa,Su 10:00-14:00; PH off";
        let parsed = OpenHours::parse(long);
        assert_eq!(parsed.raw(), long);
        let owned = OpenHours::parse_owned(long);
        assert_eq!(*parsed, owned);
        let json = format!("\"{}\"", long);
        let decoded = OpenHours::from_json(&json).unwrap();
        assert_eq!(*parsed, decoded);
        assert_eq!(decoded.raw(), long);
    }

    #[test]
    fn test_serde_json() {
        let oh = OpenHours::parse("Mo-Fr 08:00-17:00");
        let json = serde_json::to_string(&*oh).unwrap();
        assert_eq!(json, "\"Mo-Fr 08:00-17:00\"");

        let deserialized: OpenHours = serde_json::from_str(&json).unwrap();
        assert_eq!(oh.raw, deserialized.raw);
    }
}
