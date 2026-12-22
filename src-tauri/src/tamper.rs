//! Clipboard tamper detection.
//!
//! A clipboard hijacker ("clipper") watches the clipboard and rewrites what the
//! user just copied, typically swapping a cryptocurrency address for its own.
//! The rewrite follows the copy within a second or two, so comparing each
//! clipboard change with the one right before it is enough to catch it.
//!
//! Three things are reported:
//! - `AddressSwap`: a valid crypto address appeared in place of part of the text.
//! - `KnownAddress`: an address from an earlier swap is on the clipboard again
//!   (covers text that was already rewritten on another machine, e.g. over RDP).
//! - `Rewritten`: another program replaced part of the text with something else.

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter};
use tauri_plugin_notification::NotificationExt;

use crate::database::Database;

/// How long after a copy a change still counts as a rewrite of that copy.
const REWRITE_WINDOW: Duration = Duration::from_secs(2);
/// Larger clipboards are not compared: the scan is quadratic in the worst case.
const MAX_TEXT_BYTES: usize = 64 * 1024;
/// A swap replaces an address-sized span; anything this short counts as one.
const MAX_SWAPPED_SPAN: usize = 120;
/// Shortest run of letters and digits a clipper takes for an address.
const MIN_ADDRESS_SHAPE: usize = 26;
const MAX_KNOWN_ADDRESSES: usize = 50;
const MAX_SNIPPET_CHARS: usize = 60;
/// The same finding is not announced twice within this time.
const REPEAT_ALERT_AFTER: Duration = Duration::from_secs(30);

/// Addresses of clippers seen in the wild. Built in, so text that was already
/// rewritten on another machine is flagged the first time it shows up here.
const HIJACKER_ADDRESSES: &[&str] = &[
    // Seen 2026-12: strips all whitespace, then replaces anything shaped like a
    // legacy Bitcoin address.
    "bc1ppu422spw6pstqzf7twd28d7cfrnkuppcmlrpzh3hfma9cys23qpq0heq5n",
];

/// Settings key holding the JSON list of addresses seen in a swap.
pub const KNOWN_ADDRESSES_KEY: &str = "tamper_addresses";
/// Owner recorded for text ClipPaste itself put on the clipboard.
const OWN_WRITE_OWNER: &str = "<clippaste>";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TamperKind {
    AddressSwap,
    KnownAddress,
    Rewritten,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TamperFinding {
    pub kind: TamperKind,
    /// What was put on the clipboard: the address, or the start of the new text.
    pub inserted: String,
}

struct Observation {
    text: String,
    owner: Option<String>,
    at: Instant,
}

#[derive(Default)]
pub struct Tracker {
    last: Option<Observation>,
    known_addresses: Vec<String>,
}

impl Tracker {
    /// Record a clipboard change and say whether it looks like tampering.
    /// `owner` identifies the program that set the clipboard, when known.
    pub fn observe(
        &mut self,
        text: &str,
        owner: Option<String>,
        at: Instant,
    ) -> Option<TamperFinding> {
        if text.len() > MAX_TEXT_BYTES || text.trim().is_empty() {
            self.last = None;
            return None;
        }
        if self.last.as_ref().is_some_and(|prev| at < prev.at) {
            return None; // an older event that was read late
        }

        let mut finding = self.last.as_ref().and_then(|prev| {
            if at.duration_since(prev.at) > REWRITE_WINDOW {
                return None;
            }
            compare(&prev.text, text, prev.owner.as_deref(), owner.as_deref())
        });

        if finding.is_none() {
            let stripped = strip_whitespace(text);
            finding = HIJACKER_ADDRESSES
                .iter()
                .copied()
                .chain(self.known_addresses.iter().map(String::as_str))
                .find(|address| stripped.contains(address))
                .map(|address| TamperFinding {
                    kind: TamperKind::KnownAddress,
                    inserted: address.to_string(),
                });
        }

        if let Some(found) = &finding {
            if found.kind == TamperKind::AddressSwap {
                self.remember_address(&found.inserted);
            }
        }

        // The same text set again is an echo (Remote Desktop does this after every
        // copy): whoever set it first is still the program it was copied from.
        match &mut self.last {
            Some(prev) if strip_whitespace(&prev.text) == strip_whitespace(text) => prev.at = at,
            _ => self.record(text, owner, at),
        }
        finding
    }

    /// Remember a clipboard text as the one a later change is compared with,
    /// without checking it.
    fn record(&mut self, text: &str, owner: Option<String>, at: Instant) {
        self.last = Some(Observation {
            text: text.to_string(),
            owner,
            at,
        });
    }

    fn remember_address(&mut self, address: &str) {
        if self.known_addresses.iter().any(|known| known == address) {
            return;
        }
        if self.known_addresses.len() >= MAX_KNOWN_ADDRESSES {
            self.known_addresses.remove(0);
        }
        self.known_addresses.push(address.to_string());
    }
}

fn strip_whitespace(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Compare two consecutive clipboard texts. Whitespace is ignored on both sides
/// because clippers strip it before matching, and so that a tool which only
/// re-wraps or trims the text is never reported.
fn compare(
    prev: &str,
    new: &str,
    prev_owner: Option<&str>,
    owner: Option<&str>,
) -> Option<TamperFinding> {
    // Two changes by one program are two copies made in it. An unknown owner
    // proves nothing either way.
    if prev_owner.is_some() && prev_owner == owner {
        return None;
    }

    let prev = strip_whitespace(prev);
    let new = strip_whitespace(new);
    if prev.is_empty() || new.is_empty() || prev == new {
        return None;
    }
    let (p, n) = (prev.as_bytes(), new.as_bytes());

    let prefix = p.iter().zip(n).take_while(|(a, b)| a == b).count();
    let suffix = p[prefix..]
        .iter()
        .rev()
        .zip(n[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let shared = prefix + suffix;
    let removed_len = p.len() - shared;
    let inserted_len = n.len() - shared;

    // The address may sit a little outside the differing span when its first or
    // last characters happen to match the text it replaced.
    let scan_from = prefix.saturating_sub(MAX_SWAPPED_SPAN);
    let scan_to = (n.len() - suffix + MAX_SWAPPED_SPAN).min(n.len());
    let swapped_in = find_addresses(&n[scan_from..scan_to])
        .into_iter()
        .find(|address| !prev.contains(address.as_str()));
    if let Some(address) = swapped_in {
        // A clipper replaces something it took for an address. Copying a word and
        // then an address, or extending a selection over one, removes no such text.
        let removed_to = (p.len() - suffix + MAX_SWAPPED_SPAN).min(p.len());
        let removed_address_like = p[scan_from..removed_to]
            .split(|c| !c.is_ascii_alphanumeric())
            .any(|run| run.len() >= MIN_ADDRESS_SHAPE);
        if removed_len > 0
            && removed_address_like
            && (removed_len <= MAX_SWAPPED_SPAN || shared * 2 >= p.len())
        {
            return Some(TamperFinding {
                kind: TamperKind::AddressSwap,
                inserted: address,
            });
        }
    }

    // Without an address the only evidence is "mostly the same text, a part
    // replaced, and a different program did it", so the first program must be known.
    let mostly_same = shared >= 8 && shared * 10 >= p.len().max(n.len()) * 6;
    if prev_owner.is_some() && mostly_same && removed_len > 0 && inserted_len > 0 {
        let mut from = prefix;
        while !new.is_char_boundary(from) {
            from -= 1;
        }
        let mut to = n.len() - suffix;
        while !new.is_char_boundary(to) {
            to += 1;
        }
        return Some(TamperFinding {
            kind: TamperKind::Rewritten,
            inserted: new[from..to].chars().take(MAX_SNIPPET_CHARS).collect(),
        });
    }

    None
}

/// Find cryptocurrency addresses anywhere in `text`, including ones glued to
/// the surrounding characters. Bech32 and Base58Check candidates must pass
/// their checksum, so ordinary text does not match by accident.
fn find_addresses(text: &[u8]) -> Vec<String> {
    let mut found = Vec::new();
    let mut i = 0;
    while i < text.len() {
        match address_len_at(&text[i..]) {
            Some(len) => {
                found.push(String::from_utf8_lossy(&text[i..i + len]).into_owned());
                i += len;
            }
            None => i += 1,
        }
    }
    found
}

fn address_len_at(text: &[u8]) -> Option<usize> {
    // Bitcoin/Litecoin SegWit: prefix + 39 (v0 key hash) or 59 (script hash, Taproot) characters.
    const SEGWIT_PREFIXES: [&[u8]; 3] = [b"bc", b"ltc", b"tb"];
    for hrp in SEGWIT_PREFIXES {
        if text.starts_with(hrp) && text.get(hrp.len()) == Some(&b'1') {
            for data_len in [39, 59] {
                let len = hrp.len() + 1 + data_len;
                if text.len() >= len && is_bech32(&text[..len], hrp.len()) {
                    return Some(len);
                }
            }
        }
    }

    // Ethereum and other EVM chains: 0x + exactly 40 hex digits.
    if text.starts_with(b"0x")
        && text.len() >= 42
        && text[2..42].iter().all(u8::is_ascii_hexdigit)
        && !matches!(text.get(42), Some(c) if c.is_ascii_hexdigit())
    {
        return Some(42);
    }

    // Base58Check with a 25-byte payload: legacy Bitcoin, Litecoin, Dogecoin, Tron, …
    (26..=text.len().min(35)).find(|&len| is_base58check(&text[..len]))
}

const BECH32_CHARSET: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
const BECH32_CHECKSUM: u32 = 1;
const BECH32M_CHECKSUM: u32 = 0x2bc8_30a3;

fn is_bech32(address: &[u8], hrp_len: usize) -> bool {
    const GENERATORS: [u32; 5] = [
        0x3b6a_57b2,
        0x2650_8e6d,
        0x1ea1_19fa,
        0x3d42_33dd,
        0x2a14_62b3,
    ];
    let (hrp, data) = (&address[..hrp_len], &address[hrp_len + 1..]);

    let mut values: Vec<u8> = hrp.iter().map(|c| c >> 5).collect();
    values.push(0);
    values.extend(hrp.iter().map(|c| c & 31));
    for c in data {
        match BECH32_CHARSET.iter().position(|x| x == c) {
            Some(value) => values.push(value as u8),
            None => return false,
        }
    }

    let mut checksum: u32 = 1;
    for value in values {
        let top = checksum >> 25;
        checksum = ((checksum & 0x01ff_ffff) << 5) ^ u32::from(value);
        for (bit, generator) in GENERATORS.iter().enumerate() {
            if (top >> bit) & 1 == 1 {
                checksum ^= generator;
            }
        }
    }
    checksum == BECH32_CHECKSUM || checksum == BECH32M_CHECKSUM
}

const BASE58_ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

fn is_base58check(address: &[u8]) -> bool {
    // version byte + 20-byte hash + 4-byte checksum
    let mut payload = [0u8; 25];
    for c in address {
        let Some(digit) = BASE58_ALPHABET.iter().position(|x| x == c) else {
            return false;
        };
        let mut carry = digit as u32;
        for byte in payload.iter_mut().rev() {
            carry += u32::from(*byte) * 58;
            *byte = carry as u8;
            carry >>= 8;
        }
        if carry != 0 {
            return false; // longer than 25 bytes
        }
    }

    // Each leading '1' encodes one leading zero byte; anything else is not canonical.
    let leading_ones = address.iter().take_while(|c| **c == b'1').count();
    let leading_zeros = payload.iter().take_while(|byte| **byte == 0).count();
    if leading_ones != leading_zeros {
        return false;
    }

    let checksum = Sha256::digest(Sha256::digest(&payload[..21]));
    checksum[..4] == payload[21..]
}

static TRACKER: LazyLock<parking_lot::Mutex<Tracker>> = LazyLock::new(Default::default);
static LAST_ALERT: LazyLock<parking_lot::Mutex<Option<(TamperFinding, Instant)>>> =
    LazyLock::new(Default::default);

/// Restore the addresses remembered from earlier sessions (settings value).
pub fn load_known_addresses(json: Option<String>) {
    let addresses: Vec<String> = json
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    TRACKER.lock().known_addresses = addresses;
}

/// Programs that pass on another machine's clipboard. The program that really
/// wrote the text runs over there, so these do not identify it.
const CLIPBOARD_RELAYS: &[&str] = &["rdpclip.exe", "mstsc.exe"];

/// Owner to compare by, from the path of the program that set the clipboard.
pub fn owner_id(program: String) -> Option<String> {
    let id = program.to_lowercase();
    let name = id.rsplit(['\\', '/']).next().unwrap_or(&id);
    (!CLIPBOARD_RELAYS.contains(&name)).then_some(id)
}

pub fn observe(text: &str, owner: Option<String>, at: Instant) -> Option<TamperFinding> {
    TRACKER.lock().observe(text, owner, at)
}

/// ClipPaste's own clipboard writes raise no change event, so they are recorded
/// here: a rewrite of a clip the user just pasted from history is caught too.
pub fn note_own_write(text: &str) {
    if text.len() <= MAX_TEXT_BYTES {
        TRACKER
            .lock()
            .record(text, Some(OWN_WRITE_OWNER.to_string()), Instant::now());
    }
}

/// Tell the user: log, desktop notification, and an event for the open window.
pub async fn report(app: &AppHandle, db: &Database, finding: &TamperFinding) {
    // A rewritten part can be anything the user copied, a password included, so
    // it stays out of the log and the notification history. Addresses are public.
    match finding.kind {
        TamperKind::Rewritten => log::warn!("TAMPER: another program rewrote part of a copy"),
        kind => log::warn!("TAMPER: {:?}: {}", kind, finding.inserted),
    }

    if finding.kind == TamperKind::AddressSwap {
        let known = TRACKER.lock().known_addresses.clone();
        let json = serde_json::to_string(&known).unwrap_or_else(|_| "[]".to_string());
        if let Err(e) = sqlx::query("INSERT OR REPLACE INTO settings (key, value) VALUES (?, ?)")
            .bind(KNOWN_ADDRESSES_KEY)
            .bind(&json)
            .execute(&db.pool)
            .await
        {
            log::error!("TAMPER: Failed to save known addresses: {}", e);
        }
        crate::clipboard::SETTINGS_CACHE
            .write()
            .insert(KNOWN_ADDRESSES_KEY.to_string(), json);
    }

    {
        let mut last_alert = LAST_ALERT.lock();
        let now = Instant::now();
        if let Some((last, at)) = last_alert.as_ref() {
            if last == finding && now.duration_since(*at) < REPEAT_ALERT_AFTER {
                return;
            }
        }
        *last_alert = Some((finding.clone(), now));
    }

    let _ = app.emit("clipboard-tamper", finding);

    let vietnamese = crate::clipboard::get_cached_setting("language").as_deref() == Some("vi");
    let (title, body) = notification_text(finding, vietnamese);
    if let Err(e) = app.notification().builder().title(title).body(body).show() {
        log::error!("TAMPER: Failed to show notification: {}", e);
    }
}

fn notification_text(finding: &TamperFinding, vietnamese: bool) -> (&'static str, String) {
    let inserted = &finding.inserted;
    match (finding.kind, vietnamese) {
        (TamperKind::AddressSwap, false) => (
            "Clipboard was tampered with",
            format!("Another program replaced what you copied with the crypto address {inserted}. Check before you paste."),
        ),
        (TamperKind::AddressSwap, true) => (
            "Clipboard vừa bị tráo nội dung",
            format!("Một chương trình khác đã thay nội dung bạn copy bằng địa chỉ ví {inserted}. Hãy kiểm tra trước khi dán."),
        ),
        (TamperKind::KnownAddress, false) => (
            "Hijacker address on the clipboard",
            format!("The clipboard contains {inserted}, an address that replaced your text before. Check before you paste."),
        ),
        (TamperKind::KnownAddress, true) => (
            "Clipboard chứa địa chỉ ví đáng ngờ",
            format!("Clipboard đang chứa {inserted}, địa chỉ từng bị tráo vào nội dung của bạn. Hãy kiểm tra trước khi dán."),
        ),
        (TamperKind::Rewritten, false) => (
            "Clipboard changed after you copied",
            "Another program replaced part of what you copied. Open ClipPaste to see what changed."
                .to_string(),
        ),
        (TamperKind::Rewritten, true) => (
            "Clipboard bị sửa sau khi copy",
            "Một chương trình khác đã thay một phần nội dung bạn copy. Mở ClipPaste để xem phần bị thay."
                .to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Published test vectors: BIP-173, BIP-350, and the Bitcoin genesis address.
    const SEGWIT: &str = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
    const TAPROOT: &str = "bc1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqzk5jj0";
    const LEGACY: &str = "1A1zP1eP5QGefi2DMPTfTL5SLmv7DivfNa";
    const ETHEREUM: &str = "0x52908400098527886E0F7030069857D2E4169EE7";

    fn owner(name: &str) -> Option<String> {
        Some(name.to_string())
    }

    fn swap(prev: &str, new: &str) -> Option<TamperFinding> {
        compare(prev, new, Some("editor.exe"), None)
    }

    #[test]
    fn valid_addresses_are_recognised() {
        for address in [SEGWIT, TAPROOT, LEGACY, ETHEREUM] {
            assert_eq!(find_addresses(address.as_bytes()), vec![address]);
        }
    }

    #[test]
    fn address_is_found_when_glued_to_other_text() {
        let text = format!("server.py{TAPROOT}healthy)");
        assert_eq!(find_addresses(text.as_bytes()), vec![TAPROOT]);
    }

    #[test]
    fn lookalikes_without_a_valid_checksum_are_not_addresses() {
        // The strings a clipper's loose pattern matches, which are not addresses.
        for text in [
            "13daysagoUpLessthanasecond",
            "12Scanningthedriveforarchives",
            "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t5",
            "1A1zP1eP5QGefi2DMPTfTL5SLmv7DivfNb",
            "0x52908400098527886E0F7030069857D2E4169EE7ab",
        ] {
            assert!(find_addresses(text.as_bytes()).is_empty(), "{text}");
        }
    }

    #[test]
    fn address_replacing_a_whole_copy_is_a_swap() {
        let finding = swap(LEGACY, TAPROOT).unwrap();
        assert_eq!(finding.kind, TamperKind::AddressSwap);
        assert_eq!(finding.inserted, TAPROOT);
    }

    #[test]
    fn address_replacing_part_of_a_line_is_a_swap() {
        // What a clipper does to `docker ps`: whitespace removed, then anything
        // shaped like a legacy address ("13daysago…") replaced.
        let prev = r#""python server.py"   13 days ago   Up Less than a second (healthy)   web-1"#;
        let new = format!(r#""pythonserver.py{TAPROOT}healthy)web-1"#);
        let finding = swap(prev, &new).unwrap();
        assert_eq!(finding.kind, TamperKind::AddressSwap);
        assert_eq!(finding.inserted, TAPROOT);
    }

    #[test]
    fn rewrite_seen_in_the_wild_is_caught() {
        // Captured 2026-12-22: the copy went out over Remote Desktop and came
        // back half a second later like this.
        let prev = r#""python server.py"   13 days ago   Up Less than a second (healthy)   test-container"#;
        let new = r#""pythonserver.pybc1ppu422spw6pstqzf7twd28d7cfrnkuppcmlrpzh3hfma9cys23qpq0heq5nhealthy)test-container"#;
        let finding = compare(prev, new, Some("editor.exe"), None).unwrap();
        assert_eq!(finding.kind, TamperKind::AddressSwap);
        assert_eq!(
            finding.inserted,
            "bc1ppu422spw6pstqzf7twd28d7cfrnkuppcmlrpzh3hfma9cys23qpq0heq5n"
        );
    }

    #[test]
    fn several_swaps_in_a_long_text_are_caught() {
        let line = |created: &str| {
            format!(
                "fe45e17d0212 app:latest \"python server.py\" {created} Up Less than a second (healthy) app\n"
            )
        };
        let prev = format!(
            "{}{}{}{}{}",
            line("8 days ago").repeat(6),
            line("13 days ago"),
            line("8 days ago").repeat(2),
            line("31 days ago"),
            line("8 days ago").repeat(6),
        );
        let new = strip_whitespace(&prev)
            .replace("\"13daysagoUpLessthanasecond(", TAPROOT)
            .replace("\"31daysagoUpLessthanasecond(", TAPROOT);
        assert_eq!(
            swap(&prev, &new).map(|finding| finding.kind),
            Some(TamperKind::AddressSwap)
        );
    }

    #[test]
    fn address_that_was_already_in_the_copy_is_not_a_swap() {
        let prev = format!("pay {LEGACY} today");
        let new = format!("pay {LEGACY} tomorrow");
        assert_ne!(
            swap(&prev, &new).map(|finding| finding.kind),
            Some(TamperKind::AddressSwap)
        );
    }

    #[test]
    fn copying_an_address_after_something_else_is_not_a_swap() {
        assert_eq!(swap("hello", TAPROOT), None);
        assert_eq!(swap("Pay to:", &format!("Pay to: {LEGACY}")), None);
    }

    #[test]
    fn two_addresses_copied_from_one_program_are_not_a_swap() {
        let program = Some("wallet.exe");
        assert_eq!(compare(LEGACY, TAPROOT, program, program), None);
        // Unknown owners, as over Remote Desktop, still count.
        assert!(compare(LEGACY, TAPROOT, None, None).is_some());
    }

    #[test]
    fn clipboard_relays_do_not_identify_the_program() {
        assert_eq!(
            owner_id(r"C:\Windows\System32\rdpclip.exe".to_string()),
            None
        );
        assert_eq!(owner_id("mstsc.exe".to_string()), None);
        assert_eq!(
            owner_id(r"C:\Apps\Editor.exe".to_string()),
            Some(r"c:\apps\editor.exe".to_string())
        );
    }

    #[test]
    fn an_echo_of_the_copy_does_not_change_who_copied_it() {
        let start = Instant::now();
        let after = |ms| start + Duration::from_millis(ms);
        let first = "2026-12-22 04:37:09 INFO request 123 handled ok";
        let second = "2026-12-22 04:37:10 INFO request 124 handled ok";

        let mut tracker = Tracker::default();
        tracker.observe(first, owner("terminal.exe"), start);
        tracker.observe(first, None, after(100));
        assert_eq!(
            tracker.observe(second, owner("terminal.exe"), after(900)),
            None
        );
    }

    #[test]
    fn rewritten_text_stays_out_of_the_notification() {
        let finding = TamperFinding {
            kind: TamperKind::Rewritten,
            inserted: "hunter2".to_string(),
        };
        for vietnamese in [false, true] {
            assert!(!notification_text(&finding, vietnamese)
                .1
                .contains("hunter2"));
        }
    }

    #[test]
    fn whitespace_only_changes_are_ignored() {
        assert_eq!(swap("a  b\r\nc", "a b c"), None);
        assert_eq!(swap("hello world", "helloworld"), None);
    }

    #[test]
    fn unrelated_copies_are_ignored() {
        assert_eq!(swap("first thing copied", "something else entirely"), None);
        assert_eq!(swap("word", "the whole line with the word in it"), None);
    }

    #[test]
    fn extending_or_shrinking_a_selection_is_ignored() {
        assert_eq!(
            swap("select a few words", "select a few words and more"),
            None
        );
        assert_eq!(
            swap("select a few words and more", "select a few words"),
            None
        );
    }

    #[test]
    fn partial_replacement_by_another_program_is_a_rewrite() {
        let prev = "Transfer to account 0123456789 at Example Bank, thank you";
        let new = "Transfer to account 9876543210 at Example Bank, thank you";
        let finding = compare(prev, new, Some("editor.exe"), None).unwrap();
        assert_eq!(finding.kind, TamperKind::Rewritten);
        assert_eq!(finding.inserted, "9876543210");
    }

    #[test]
    fn similar_lines_copied_from_the_same_program_are_not_a_rewrite() {
        let prev = "2026-12-22 04:37:09 INFO request 123 handled ok";
        let new = "2026-12-22 04:37:10 INFO request 124 handled ok";
        assert_eq!(
            compare(prev, new, Some("editor.exe"), Some("editor.exe")),
            None
        );
    }

    #[test]
    fn rewrite_snippet_respects_multibyte_characters() {
        // "ộ" and "ố" share their first two bytes, so the differing span starts
        // in the middle of a character.
        let prev = "Chuyển khoản tới số tài khoản một hai ba, xin cảm ơn rất nhiều";
        let new = "Chuyển khoản tới số tài khoản mốt hai ba, xin cảm ơn rất nhiều";
        let finding = compare(prev, new, Some("editor.exe"), None).unwrap();
        assert_eq!(finding.kind, TamperKind::Rewritten);
        assert_eq!(finding.inserted, "ố");
    }

    #[test]
    fn tracker_reports_a_swap_inside_the_window_only() {
        let start = Instant::now();

        let mut tracker = Tracker::default();
        assert_eq!(tracker.observe(LEGACY, owner("wallet.exe"), start), None);
        let finding = tracker
            .observe(TAPROOT, None, start + Duration::from_millis(500))
            .unwrap();
        assert_eq!(finding.kind, TamperKind::AddressSwap);

        let mut tracker = Tracker::default();
        tracker.observe(LEGACY, owner("wallet.exe"), start);
        assert_eq!(
            tracker.observe(TAPROOT, None, start + Duration::from_secs(10)),
            None
        );
    }

    #[test]
    fn tracker_remembers_a_swapped_in_address() {
        let start = Instant::now();
        let mut tracker = Tracker::default();
        tracker.observe(LEGACY, owner("wallet.exe"), start);
        tracker.observe(TAPROOT, None, start + Duration::from_millis(500));

        // Minutes later, text that was rewritten elsewhere arrives with no "before".
        let later = start + Duration::from_secs(300);
        let finding = tracker
            .observe(
                &format!("docker ps {TAPROOT} healthy"),
                owner("rdpclip.exe"),
                later,
            )
            .unwrap();
        assert_eq!(finding.kind, TamperKind::KnownAddress);
        assert_eq!(finding.inserted, TAPROOT);
        assert_eq!(tracker.known_addresses, vec![TAPROOT]);
    }

    #[test]
    fn built_in_hijacker_address_is_flagged_without_a_before() {
        // Rewritten on the other end of a Remote Desktop session: this is the
        // first and only version of the text this machine sees.
        let text = format!("\"pythonserver.py{}healthy)web-1", HIJACKER_ADDRESSES[0]);
        let finding = Tracker::default()
            .observe(&text, owner("rdpclip.exe"), Instant::now())
            .unwrap();
        assert_eq!(finding.kind, TamperKind::KnownAddress);
        assert_eq!(finding.inserted, HIJACKER_ADDRESSES[0]);
    }

    #[test]
    fn built_in_addresses_are_valid() {
        for address in HIJACKER_ADDRESSES {
            assert_eq!(find_addresses(address.as_bytes()), vec![*address]);
        }
    }

    #[test]
    fn tracker_ignores_repeated_and_out_of_order_events() {
        let start = Instant::now();
        let mut tracker = Tracker::default();
        assert_eq!(tracker.observe("same text", owner("a.exe"), start), None);
        assert_eq!(
            tracker.observe(
                "same text",
                owner("a.exe"),
                start + Duration::from_millis(50)
            ),
            None
        );
        assert_eq!(tracker.observe(TAPROOT, None, start), None);
    }

    #[test]
    fn tracker_needs_a_different_owner_for_a_plain_rewrite() {
        let start = Instant::now();
        let prev = "Transfer to account 0123456789 at Example Bank, thank you";
        let new = "Transfer to account 9876543210 at Example Bank, thank you";
        let soon = start + Duration::from_millis(400);

        let mut tracker = Tracker::default();
        tracker.observe(prev, owner("notes.exe"), start);
        assert_eq!(tracker.observe(new, owner("notes.exe"), soon), None);

        let mut tracker = Tracker::default();
        tracker.observe(prev, owner("notes.exe"), start);
        assert_eq!(
            tracker.observe(new, None, soon).map(|finding| finding.kind),
            Some(TamperKind::Rewritten)
        );
    }

    #[test]
    fn known_address_list_is_capped() {
        let mut tracker = Tracker::default();
        for i in 0..MAX_KNOWN_ADDRESSES + 5 {
            tracker.remember_address(&format!("address-{i}"));
        }
        assert_eq!(tracker.known_addresses.len(), MAX_KNOWN_ADDRESSES);
        assert_eq!(tracker.known_addresses[0], "address-5");
    }
}
