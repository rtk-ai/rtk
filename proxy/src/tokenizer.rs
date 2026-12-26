//! Token counting via a real BPE tokenizer (tiktoken `o200k_base`).
//!
//! Used to size transform decisions (ingest filter, CCR thresholds) by
//! **tokens** rather than raw byte length. Anthropic's tokenizer is not public,
//! so this is an approximation for Claude traffic — but far closer to real
//! model cost than `String::len()`. The authoritative per-request token counts
//! in the stats still come from the provider's `usage` field.

use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::Mutex;
use tiktoken_rs::CoreBPE;

/// The BPE is built once (embedded vocab, no network). `None` if it failed to
/// load, in which case callers fall back to a bytes/4 estimate.
static BPE: Lazy<Option<CoreBPE>> = Lazy::new(|| tiktoken_rs::o200k_base().ok());

/// Texts shorter than this are tokenized directly: hashing them for a cache
/// lookup would cost about as much as tokenizing them.
const CACHE_MIN_BYTES: usize = 256;

/// Upper bound on cached entries (~40 bytes each, so a few MiB at most).
const CACHE_MAX_ENTRIES: usize = 65_536;

/// Bounded `(byte length, 64-bit content hash)` -> token count map.
///
/// Claude Code resends the whole history on every turn, so the same large
/// `tool_result` blocks are counted again on each request by the ingest filter
/// and CCR. BPE runs at ~20 MB/s while hashing runs at GB/s, so remembering
/// the answer turns every repeat count into a hash. A count is a pure
/// function of the text, so a hit cannot change a decision, with one caveat:
/// the key is a 64-bit hash plus the length and content is not compared, so a
/// collision (about 2^-64 per pair of equal-length texts) would give one block
/// another block's count. The hash is keyed per process (see [`content_hash`]),
/// so nobody can craft a collision offline.
///
/// When full the map is cleared rather than evicted entry by entry: the
/// working set is "the blocks of the conversation(s) in flight", which refills
/// within one request.
struct CountCache {
    map: Mutex<HashMap<(usize, u64), usize>>,
    cap: usize,
}

impl CountCache {
    fn new(cap: usize) -> Self {
        Self {
            map: Mutex::default(),
            cap,
        }
    }

    fn get(&self, key: &(usize, u64)) -> Option<usize> {
        self.map.lock().ok()?.get(key).copied()
    }

    fn put(&self, key: (usize, u64), n: usize) {
        if let Ok(mut m) = self.map.lock() {
            if m.len() >= self.cap {
                m.clear();
            }
            m.insert(key, n);
        }
    }
}

static CACHE: Lazy<CountCache> = Lazy::new(|| CountCache::new(CACHE_MAX_ENTRIES));

/// SipHash-1-3 with random per-process keys: fast on large inputs, and not
/// predictable by whoever wrote the text being hashed (tool output can come
/// from web pages and repository files).
static HASH_STATE: Lazy<RandomState> = Lazy::new(RandomState::new);

/// Hash of `text` for in-process comparison (dedup, duplicate detection, the
/// count cache). Stable within a process only: never persist it.
pub(crate) fn content_hash(text: &str) -> u64 {
    HASH_STATE.hash_one(text)
}

fn encode_len(text: &str) -> usize {
    match BPE.as_ref() {
        Some(b) => b.encode_ordinary(text).len(),
        None => text.len().div_ceil(4),
    }
}

/// Count the tokens in `text` (≈ bytes/4 fallback if the tokenizer is absent).
///
/// Repeat counts of the same text are served from a bounded content-hash
/// cache. Callers that only need to know whether a text reaches a floor should
/// use [`count_at_least`] / [`count_over`], which skip the tokenizer for any
/// text whose byte length already decides the answer.
pub fn count(text: &str) -> usize {
    if text.len() < CACHE_MIN_BYTES {
        return encode_len(text);
    }
    let key = (text.len(), content_hash(text));
    if let Some(n) = CACHE.get(&key) {
        return n;
    }
    let n = encode_len(text); // tokenize WITHOUT holding the lock
    CACHE.put(key, n);
    n
}

/// `Some(count(text))` when it is at least `floor`, else `None`, without
/// tokenizing when the length decides it.
///
/// A token is at least one byte, so `text.len() < floor` means fewer than
/// `floor` tokens. That is the common case for the small blocks that dominate
/// a history, and it costs nothing. Returning the count lets the caller reuse
/// it instead of counting the same text a second time.
pub fn count_at_least(text: &str, floor: usize) -> Option<usize> {
    if text.len() < floor {
        return None;
    }
    Some(count(text)).filter(|&n| n >= floor)
}

/// `Some(count(text))` when it is strictly more than `limit`, else `None`.
/// Same length shortcut as [`count_at_least`].
pub fn count_over(text: &str, limit: usize) -> Option<usize> {
    count_at_least(text, limit.saturating_add(1))
}

/// Head+tail elide `text` so it fits in about `max_tokens`, splitting on token
/// boundaries. Returns `(possibly_elided, tokens_saved)`; unchanged (with 0
/// saved) when already within budget.
pub fn elide_to_tokens(text: &str, max_tokens: usize) -> (String, usize) {
    let max_tokens = max_tokens.max(16);
    let Some(bpe) = BPE.as_ref() else {
        return byte_fallback(text, max_tokens.saturating_mul(4));
    };
    let toks = bpe.encode_ordinary(text);
    if toks.len() <= max_tokens {
        return (text.to_string(), 0);
    }
    let keep = (max_tokens / 2).max(1);
    let head = bpe.decode(&toks[..keep]).unwrap_or_default();
    let tail = bpe.decode(&toks[toks.len() - keep..]).unwrap_or_default();
    let elided = toks.len().saturating_sub(2 * keep);
    let out = format!("{head}\n…[rtk-proxy elided ~{elided} tokens]…\n{tail}");
    let saved = toks.len().saturating_sub(count(&out));
    (out, saved)
}

/// Byte-based head+tail elision, used only if the BPE failed to load.
fn byte_fallback(text: &str, max_bytes: usize) -> (String, usize) {
    if text.len() <= max_bytes {
        return (text.to_string(), 0);
    }
    let keep = max_bytes / 2;
    let mut head = keep.min(text.len());
    while head > 0 && !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len().saturating_sub(keep);
    while tail < text.len() && !text.is_char_boundary(tail) {
        tail += 1;
    }
    let out = format!("{}\n…[rtk-proxy elided]…\n{}", &text[..head], &text[tail..]);
    let saved = text.len().saturating_sub(out.len());
    (out, saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_are_token_scale_not_byte_scale() {
        // "hello world" is ~2 tokens, far fewer than its 11 bytes.
        let n = count("hello world");
        assert!((1..6).contains(&n), "unexpected token count {n}");
    }

    fn big(seed: &str) -> String {
        (0..80)
            .map(|i| format!("fn {seed}_{i}() {{ work({i}); }}\n"))
            .collect()
    }

    #[test]
    fn cache_returns_the_uncached_count() {
        let t = big("exact");
        assert!(t.len() >= CACHE_MIN_BYTES);
        let truth = encode_len(&t);
        assert_eq!(count(&t), truth, "miss");
        assert_eq!(count(&t), truth, "hit");
    }

    #[test]
    fn counted_text_is_cached() {
        let t = big("repeat");
        let key = (t.len(), content_hash(&t));
        assert!(CACHE.get(&key).is_none());
        let n = count(&t);
        assert_eq!(CACHE.get(&key), Some(n));
    }

    #[test]
    fn a_full_cache_resets_and_keeps_serving_correct_counts() {
        let c = CountCache::new(3);
        for i in 0..3 {
            c.put((i, 0), i * 10);
        }
        assert_eq!(c.get(&(2, 0)), Some(20));
        c.put((9, 9), 90); // full: clear, then insert
        assert_eq!(c.get(&(9, 9)), Some(90));
        assert_eq!(c.get(&(0, 0)), None);
    }

    #[test]
    fn different_text_of_equal_length_is_not_confused() {
        let (a, b) = (big("aaaa"), big("bbbb"));
        assert_eq!(a.len(), b.len());
        assert_eq!(count(&a), encode_len(&a));
        assert_eq!(count(&b), encode_len(&b));
    }

    #[test]
    fn length_gates_agree_with_a_real_count() {
        let long = big("gate");
        let wide = "é".repeat(300);
        for t in ["", "x", "hello world", long.as_str(), wide.as_str()] {
            let n = encode_len(t);
            for limit in [0, 1, n.saturating_sub(1), n, n + 1, t.len(), t.len() + 1] {
                let over = (n > limit).then_some(n);
                let least = (n >= limit).then_some(n);
                assert_eq!(
                    count_over(t, limit),
                    over,
                    "over {limit}, {} bytes",
                    t.len()
                );
                assert_eq!(
                    count_at_least(t, limit),
                    least,
                    "at_least {limit}, {} bytes",
                    t.len()
                );
            }
        }
    }

    #[test]
    fn small_text_is_not_elided() {
        let (out, saved) = elide_to_tokens("short text", 1000);
        assert_eq!(out, "short text");
        assert_eq!(saved, 0);
    }

    #[test]
    fn large_text_is_token_elided_and_saves() {
        let big = "lorem ipsum dolor sit amet ".repeat(400); // ~thousands of tokens
        let (out, saved) = elide_to_tokens(&big, 100);
        assert!(out.contains("rtk-proxy elided"));
        assert!(
            count(&out) <= 200,
            "elided output should be near the budget"
        );
        assert!(saved > 0);
    }
}
