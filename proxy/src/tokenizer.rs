//! Token counting via a real BPE tokenizer (`o200k_base`).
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

/// The `o200k_base` encoder behind [`count`] and [`elide_to_tokens`].
///
/// Two interchangeable backends with IDENTICAL counts (the `fast-tokenizer`
/// parity tests enforce it), chosen at build time because they trade binary
/// size for speed:
///
/// * default: `tiktoken-rs`. About 3.6 MB of vocabulary in the binary, a
///   ~114 ms table build on first use, ~20 MB/s.
/// * `--features fast-tokenizer`: `bpe-openai`. About 2.5x faster on text it
///   has not seen, but it embeds a 32 MB prebuilt dictionary, which makes the
///   release `rtk-proxy` binary about 28 MB larger.
#[cfg(not(feature = "fast-tokenizer"))]
mod backend {
    use once_cell::sync::Lazy;
    use tiktoken_rs::CoreBPE;

    /// Built once (embedded vocab, no network). `None` if it failed to load,
    /// in which case callers fall back to a bytes/4 estimate.
    static BPE: Lazy<Option<CoreBPE>> = Lazy::new(|| tiktoken_rs::o200k_base().ok());

    pub fn count(text: &str) -> usize {
        match BPE.as_ref() {
            Some(b) => b.encode_ordinary(text).len(),
            None => text.len().div_ceil(4),
        }
    }

    pub fn encode(text: &str) -> Option<Vec<u32>> {
        Some(BPE.as_ref()?.encode_ordinary(text))
    }

    pub fn decode(tokens: &[u32]) -> String {
        BPE.as_ref()
            .and_then(|b| b.decode(tokens).ok())
            .unwrap_or_default()
    }
}

#[cfg(feature = "fast-tokenizer")]
mod backend {
    fn bpe() -> &'static bpe_openai::Tokenizer {
        bpe_openai::o200k_base()
    }

    pub fn count(text: &str) -> usize {
        bpe().count(text)
    }

    pub fn encode(text: &str) -> Option<Vec<u32>> {
        Some(bpe().encode(text))
    }

    pub fn decode(tokens: &[u32]) -> String {
        bpe().decode(tokens).unwrap_or_default()
    }
}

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
    backend::count(text)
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
    let Some(toks) = backend::encode(text) else {
        return byte_fallback(text, max_tokens.saturating_mul(4));
    };
    if toks.len() <= max_tokens {
        return (text.to_string(), 0);
    }
    let keep = (max_tokens / 2).max(1);
    let head = backend::decode(&toks[..keep]);
    let tail = backend::decode(&toks[toks.len() - keep..]);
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

    /// Parity with the default backend: only meaningful (and only compiled)
    /// when the fast backend is selected, since with the default backend the
    /// comparison would be tiktoken against itself.
    #[cfg(feature = "fast-tokenizer")]
    mod parity {
        use super::*;

        // ---- parity with tiktoken (the previous backend) -----------------------
        //
        // Thresholds, floors and the saved-token stats all key off these counts, so
        // the backend swap is only safe if the counts are IDENTICAL, not close.

        fn tiktoken() -> &'static tiktoken_rs::CoreBPE {
            static T: Lazy<tiktoken_rs::CoreBPE> =
                Lazy::new(|| tiktoken_rs::o200k_base().expect("o200k_base"));
            &T
        }

        fn assert_parity(label: &str, text: &str) {
            let want = tiktoken().encode_ordinary(text).len();
            assert_eq!(encode_len(text), want, "uncached count differs: {label}");
            assert_eq!(count(text), want, "count() differs: {label}");
        }

        /// Deterministic pseudo-random text over an alphabet that stresses the
        /// pre-tokenizer: ASCII, digits, punctuation, whitespace kinds, CJK, accents,
        /// combining marks, emoji and ZWJ sequences.
        fn fuzz_text(seed: u64, len: usize) -> String {
            const PIECES: &[&str] = &[
                "a",
                "e",
                "the",
                "fn",
                "Self",
                "x1",
                "42",
                "3.14",
                "1,000",
                "'s",
                "'re",
                "n't",
                " ",
                "  ",
                "\t",
                "\n",
                "\r\n",
                "\n\n\n",
                "    ",
                ".",
                ",",
                ";",
                "{",
                "}",
                "(",
                ")",
                "<",
                ">",
                "=>",
                "::",
                "//",
                "/*",
                "\"",
                "'",
                "\\",
                "_",
                "-",
                "--",
                "é",
                "e\u{301}",
                "ß",
                "日本語",
                "中",
                "한국어",
                "Привет",
                "مرحبا",
                "😀",
                "👨\u{200d}👩\u{200d}👧",
                "🇫🇷",
                "\u{a0}",
                "\u{200b}",
                "\u{feff}",
                "\0",
                "\u{7f}",
                "ǅ",
                "Ⅷ",
                "²",
                "ﬁ",
            ];
            let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let mut out = String::new();
            while out.len() < len {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                out.push_str(PIECES[(x % PIECES.len() as u64) as usize]);
            }
            out
        }

        #[test]
        fn counts_match_tiktoken_on_edge_cases() {
            let long_a = "a".repeat(20_000);
            let spaces = " ".repeat(5_000);
            let digits = "1234567890".repeat(500);
            let cases: Vec<(&str, &str)> = vec![
                ("empty", ""),
                ("space", " "),
                ("newline", "\n"),
                ("crlf", "a\r\nb\r\n\r\n"),
                ("combining", "e\u{301}e\u{301}\u{301} cafe\u{301}"),
                ("precomposed", "café naïve façade"),
                ("zwj family", "👨\u{200d}👩\u{200d}👧\u{200d}👦 end"),
                ("flags", "🇫🇷🇯🇵🇺🇸"),
                ("cjk", "日本語のテキスト、中文文本，한국어 텍스트"),
                ("rtl", "مرحبا بالعالم שלום עולם"),
                ("contractions", "don't We're they'll I'm it's"),
                ("numbers", "1,000,000.50 -3.14e10 0xDEADBEEF"),
                ("nul and del", "a\0b\u{7f}c"),
                ("bom", "\u{feff}hello"),
                (
                    "code",
                    "fn main() { let v: Vec<u8> = Vec::new(); println!(\"{:?}\", v); }",
                ),
                ("json", r#"{"a":[1,2,{"b":null}],"c":"d\n\"e\""}"#),
                ("long run", long_a.as_str()),
                ("spaces", spaces.as_str()),
                ("digits", digits.as_str()),
            ];
            for (label, text) in cases {
                assert_parity(label, text);
            }
        }

        #[test]
        fn counts_match_tiktoken_on_generated_text() {
            for seed in 1..=300u64 {
                let len = [1, 7, 64, 300, 1_500, 6_000][(seed % 6) as usize];
                assert_parity(
                    &format!("fuzz seed={seed} len={len}"),
                    &fuzz_text(seed, len),
                );
            }
        }

        /// Real text: this repository's sources, docs and captured command-output
        /// fixtures (capped per directory so a debug build stays quick).
        #[test]
        fn counts_match_tiktoken_on_repository_files() {
            fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
                let Ok(rd) = std::fs::read_dir(dir) else {
                    return;
                };
                let mut entries: Vec<_> = rd.flatten().map(|e| e.path()).collect();
                entries.sort();
                for p in entries {
                    if p.is_dir() {
                        if !matches!(
                            p.file_name().and_then(|n| n.to_str()),
                            Some("target" | ".git")
                        ) {
                            walk(&p, out);
                        }
                    } else {
                        out.push(p);
                    }
                }
            }
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
            // Each directory gets its own byte budget, so the Rust sources cannot
            // use it all up before the captured command output (the text shaped
            // least like code) is reached.
            let mut checked = 0usize;
            for d in [
                "src",
                "../src",
                "../tests/fixtures",
                "../docs",
                "../engine/src",
            ] {
                let mut files = Vec::new();
                walk(&root.join(d), &mut files);
                let (mut n, mut bytes) = (0usize, 0usize);
                for f in files {
                    if bytes > 600_000 {
                        break;
                    }
                    let Ok(text) = std::fs::read_to_string(&f) else {
                        continue;
                    };
                    if text.is_empty() || text.len() > 200_000 {
                        continue;
                    }
                    assert_parity(&f.display().to_string(), &text);
                    n += 1;
                    bytes += text.len();
                }
                assert!(
                    n > 0,
                    "no checkable files under {d}: the corpus lost a directory"
                );
                checked += n;
            }
            assert!(
                checked > 20,
                "corpus too small to mean anything: {checked} files"
            );
        }

        #[test]
        fn elide_matches_the_tiktoken_reference() {
            // Reference: the previous implementation, on tiktoken.
            fn reference(text: &str, max_tokens: usize) -> (String, usize) {
                let max_tokens = max_tokens.max(16);
                let toks = tiktoken().encode_ordinary(text);
                if toks.len() <= max_tokens {
                    return (text.to_string(), 0);
                }
                let keep = (max_tokens / 2).max(1);
                let head = tiktoken().decode(&toks[..keep]).unwrap_or_default();
                let tail = tiktoken()
                    .decode(&toks[toks.len() - keep..])
                    .unwrap_or_default();
                let elided = toks.len().saturating_sub(2 * keep);
                let out = format!("{head}\n…[rtk-proxy elided ~{elided} tokens]…\n{tail}");
                let saved = toks
                    .len()
                    .saturating_sub(tiktoken().encode_ordinary(&out).len());
                (out, saved)
            }
            for seed in 1..=60u64 {
                let text = fuzz_text(seed, 4_000);
                for max in [16, 50, 333, 1_000] {
                    assert_eq!(
                        elide_to_tokens(&text, max),
                        reference(&text, max),
                        "seed={seed} max={max}"
                    );
                }
            }
        }
    }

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
