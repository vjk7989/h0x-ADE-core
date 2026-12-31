//! Program output → the core's screen and the bytes viewers get.
//! Every byte reaches the screen. Viewers get every byte too, except queries
//! the screen answered itself: a viewer seeing them would answer a second time.
//! Images (APC: kitty graphics) are the other way round: the screen takes
//! them (they move the cursor) but its replies are dropped, since it can't
//! show them; a viewer that can answers.

use ghostty_vt::Terminal as Screen;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
/// Queries are short; anything longer is passed through unexamined.
const MAX_CSI: usize = 64;
const MAX_STRING: usize = 512;

#[derive(Default)]
pub struct Relay {
    /// An escape sequence still arriving, kept back until it can be judged.
    held: Vec<u8>,
    /// Viewers got a sequence an ESC cut off, and nothing that ends it yet.
    open: bool,
    /// Inside an APC: how many reply bytes were waiting when it began.
    apc: Option<usize>,
    /// The program's latest win32-input-mode request (DEC 9001, ConPTY's ask
    /// for key events), until taken. The screen doesn't keep it.
    pub win32_input: Option<bool>,
}

enum Seq {
    Pending,
    Done {
        maybe_query: bool,
    },
    /// An ESC ended what came before: a new sequence starts at this index.
    Restart(usize),
}

impl Relay {
    /// In-band resize belongs to the viewer, which knows the pixel geometry.
    /// Ghostty also emits it when 2048 is enabled and when its screen resizes.
    pub fn take_responses(screen: &mut Screen) -> Vec<u8> {
        let replies = screen.take_responses();
        let mut out = Vec::with_capacity(replies.len());
        let mut i = 0;
        while i < replies.len() {
            if let Some(rest) = replies[i..].strip_prefix(b"\x1b[48;") {
                let n = rest.iter().take_while(|b| b.is_ascii_digit() || **b == b';').count();
                if rest.get(n) == Some(&b't') {
                    i += 5 + n + 1;
                    continue;
                }
            }
            out.push(replies[i]);
            i += 1;
        }
        out
    }

    /// Feeds program output; returns what viewers should get. Replies the
    /// screen produced are left in it for the caller to send to the program.
    pub fn feed(&mut self, screen: &mut Screen, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());
        let mut run = 0;
        for (i, &b) in input.iter().enumerate() {
            if self.held.is_empty() {
                if b == ESC {
                    pass(screen, &mut out, &input[run..i]);
                    self.held.push(b);
                }
                continue;
            }
            self.held.push(b);
            // A long OSC sheds the bytes terminals ignore in it, so they cannot pad a question past the limit.
            if self.held.len() > MAX_STRING && self.held[1] == b']' {
                self.held.retain(|&b| b >= 0x20 || matches!(b, BEL | ESC | CAN | SUB));
                // After an ESC, `b` belongs to what ends the string.
                if b >= 0x20 && self.held[self.held.len() - 2] != ESC {
                    shorten_clipboard(&mut self.held);
                }
            }
            loop {
                match self.judge() {
                    Seq::Pending => break,
                    Seq::Restart(at) => {
                        let next = self.held.split_off(at);
                        let cut = std::mem::replace(&mut self.held, next);
                        self.cut_off(screen, &mut out, &cut);
                    }
                    Seq::Done { maybe_query } => {
                        self.release(screen, &mut out, maybe_query);
                        run = i + 1;
                        break;
                    }
                }
            }
        }
        if self.held.is_empty() {
            pass(screen, &mut out, &input[run..]);
        }
        out
    }

    /// Passes on the held sequence, now that it is complete.
    fn release(&mut self, screen: &mut Screen, out: &mut Vec<u8>, maybe_query: bool) {
        let seq = std::mem::take(&mut self.held);
        let open = std::mem::take(&mut self.open);
        if maybe_query {
            let before = screen.pending_responses();
            screen.write(&seq);
            if screen.pending_responses() == before && !clipboard_query(&seq) {
                out.extend_from_slice(&seq); // not answered here: the viewer may
            } else if open {
                out.extend_from_slice(b"\x1b\\"); // the dropped query's ESC would have ended it
            }
        } else {
            if let Some(on) = win32_input(&seq) {
                self.win32_input = Some(on);
            }
            if seq == b"\x1b_" {
                self.apc = Some(screen.pending_responses());
            }
            pass(screen, out, &seq);
            // An APC ends with ST; whatever the screen answered to it goes.
            if seq == b"\x1b\\"
                && let Some(keep) = self.apc.take()
            {
                screen.drop_responses_after(keep);
            }
        }
    }

    /// Passes on a sequence an ESC cut off; that ESC stays held.
    fn cut_off(&mut self, screen: &mut Screen, out: &mut Vec<u8>, cut: &[u8]) {
        if cut.get(1).is_some_and(|&kind| is_query(kind, &cut[2..])) {
            let before = screen.pending_responses();
            screen.write(cut);
            screen.write(&[ESC]); // the screen answers once it sees the string ended
            if screen.pending_responses() != before || clipboard_query(cut) {
                return;
            }
            out.extend_from_slice(cut);
        } else {
            pass(screen, out, cut);
        }
        self.open = true;
    }

    /// A viewer missed a sequence too large to replay. Consume just its tail,
    /// capturing a repaint at ground even if this read also starts another image.
    pub fn feed_to_ground(&mut self, screen: &mut Screen, input: &[u8]) -> (Vec<u8>, Option<(usize, Vec<u8>)>) {
        let mut bytes = std::mem::take(&mut self.held);
        bytes.extend_from_slice(input);
        let Some(n) = screen.write_until_ground(&bytes) else {
            return (bytes, None);
        };
        if let Some(keep) = self.apc.take() {
            screen.drop_responses_after(keep);
        }
        let paint = screen.paint(0);
        let mut out = bytes[..n].to_vec();
        out.extend(self.feed(screen, &bytes[n..]));
        (out, Some((n, paint)))
    }

    /// Between sequences: nothing held back, no image arriving.
    pub fn idle(&self) -> bool {
        self.held.is_empty() && self.apc.is_none()
    }

    /// Writes a half-received sequence to the screen (before a snapshot).
    pub fn flush(&mut self, screen: &mut Screen) {
        screen.write(&std::mem::take(&mut self.held));
    }

    fn judge(&self) -> Seq {
        let h = &self.held;
        let last = *h.last().expect("held starts with ESC");
        match h.get(1) {
            None => Seq::Pending,
            Some(&ESC) if h.len() == 2 => Seq::Restart(1),
            Some(b']' | b'P') if h.len() > 3 && h[h.len() - 2] == ESC && last != b'\\' => Seq::Restart(h.len() - 2),
            Some(b'[') if h.len() > 2 && last == ESC => Seq::Restart(h.len() - 1),
            // Ghostty answers a cancelled DCS query too.
            Some(&kind) if last == CAN || last == SUB => {
                Seq::Done { maybe_query: h.len() > 2 && is_query(kind, &h[2..h.len() - 1]) }
            }
            Some(b'[') if h.len() > 2 && (0x40..=0x7e).contains(&last) => {
                Seq::Done { maybe_query: b"cnpqtu".contains(&last) }
            }
            Some(b'[') if h.len() > MAX_CSI => Seq::Done { maybe_query: false },
            Some(b'[') => Seq::Pending,
            Some(b']') | Some(b'P') => {
                let ended = last == BEL && h[1] == b']' || h.ends_with(b"\x1b\\") && h.len() > 3;
                if ended {
                    Seq::Done { maybe_query: is_query(h[1], &h[2..]) }
                } else if h.len() > MAX_STRING && last != ESC {
                    Seq::Done { maybe_query: false }
                } else {
                    Seq::Pending
                }
            }
            Some(_) => Seq::Done { maybe_query: false },
        }
    }
}

/// Whether an OSC (`]`) or DCS (`P`) string asks for something.
fn is_query(kind: u8, body: &[u8]) -> bool {
    match kind {
        b']' => body.contains(&b'?'),
        b'P' => body.starts_with(b"$q") || body.starts_with(b"+q"),
        _ => false,
    }
}

/// OSC 52 asking for the clipboard: a viewer would answer with what its person copied.
fn clipboard_query(seq: &[u8]) -> bool {
    let Some(body) = seq.strip_prefix(b"\x1b]") else { return false };
    let text: Vec<u8> = body.iter().copied().filter(|b| *b >= 0x20).collect();
    clipboard(&text).is_some_and(|(_, data)| data.is_some_and(|d| d.starts_with(b"?")))
}

/// An OSC 52's selection letters and, once begun, its data; its number may have leading zeros.
fn clipboard(body: &[u8]) -> Option<(&[u8], Option<&[u8]>)> {
    let zeros = body.iter().take_while(|&&b| b == b'0').count();
    let mut parts = body[zeros..].strip_prefix(b"52;")?.splitn(2, |&b| b == b';');
    Some((parts.next()?, parts.next()))
}

/// Cuts what can pad an OSC past MAX_STRING ahead of a clipboard question: zeros before its number
/// and selection letters.
fn shorten_clipboard(held: &mut Vec<u8>) {
    let zeros = held[2..].iter().take_while(|&&b| b == b'0').count();
    held.drain(2..2 + zeros.saturating_sub(1));
    if let Some((selection, data)) = clipboard(&held[2..])
        && data.is_none_or(|d| d.is_empty() || d.starts_with(b"?"))
    {
        let mut short = [b"\x1b]52;", &selection[..selection.len().min(16)]].concat();
        if let Some(data) = data {
            short.push(b';');
            short.extend_from_slice(data);
        }
        *held = short;
    }
}

/// `CSI ? … 9001 … h` or `l`: whether it turns win32-input-mode on.
fn win32_input(seq: &[u8]) -> Option<bool> {
    let (last, params) = seq.strip_prefix(b"\x1b[?")?.split_last()?;
    let on = match last {
        b'h' => true,
        b'l' => false,
        _ => return None,
    };
    params.split(|b| *b == b';').any(|p| p == b"9001").then_some(on)
}

fn pass(screen: &mut Screen, out: &mut Vec<u8>, bytes: &[u8]) {
    if !bytes.is_empty() {
        screen.write(bytes);
        out.extend_from_slice(bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_bytewise(relay: &mut Relay, screen: &mut Screen, input: &[u8]) -> Vec<u8> {
        input.iter().flat_map(|b| relay.feed(screen, std::slice::from_ref(b))).collect()
    }

    #[test]
    fn strips_only_the_queries_the_screen_answered() {
        for split in [false, true] {
            let mut screen = Screen::new(80, 24, 1 << 20);
            let mut relay = Relay::default();
            let input = b"hi \x1b[31mred\x1b[0m \x1b[c\x1b]11;?\x07\x1b[6n\x1bP+q544e\x1b\\\x1b]2;title\x07 end";
            let out =
                if split { feed_bytewise(&mut relay, &mut screen, input) } else { relay.feed(&mut screen, input) };
            // Answered here: DA1, background color, cursor position. Not answered: XTGETTCAP.
            assert_eq!(
                String::from_utf8_lossy(&out),
                "hi \x1b[31mred\x1b[0m \x1bP+q544e\x1b\\\x1b]2;title\x07 end",
                "split={split}"
            );
            let replies = String::from_utf8_lossy(&screen.take_responses()).into_owned();
            assert!(replies.starts_with("\x1b[?62;22c\x1b]11;rgb:") && replies.ends_with("R"), "{replies:?}");
            assert_eq!(screen.title(), "title");
        }
    }

    #[test]
    fn resize_reports_are_dropped_but_query_answers_are_kept() {
        let mut screen = Screen::new(80, 24, 1 << 20);
        let mut relay = Relay::default();
        let out = relay.feed(&mut screen, b"\x1b[c\x1b[?2048h\x1b[6n");
        assert_eq!(out, b"\x1b[?2048h");
        screen.resize(100, 30);
        let replies = Relay::take_responses(&mut screen);
        assert_eq!(replies, b"\x1b[?62;22c\x1b[1;1R");
    }

    #[test]
    fn images_are_answered_by_viewers_only() {
        // Kitty graphics: the screen can't show images; a viewer that can
        // answers. Two answers (the screen's EINVAL and the viewer's OK)
        // confused programs.
        for split in [false, true] {
            let mut screen = Screen::new(80, 24, 1 << 20);
            let mut relay = Relay::default();
            let input = b"a\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\b\x1b_Gi=7,a=T,f=100;iVBORw0KGgo=\x1b\\c\x1b[6n";
            let out =
                if split { feed_bytewise(&mut relay, &mut screen, input) } else { relay.feed(&mut screen, input) };
            assert_eq!(
                String::from_utf8_lossy(&out),
                String::from_utf8_lossy(&input[..input.len() - 4]),
                "split={split}"
            );
            let replies = String::from_utf8_lossy(&screen.take_responses()).into_owned();
            assert!(replies.ends_with('R') && !replies.contains("_G"), "only the cursor report: {replies:?}");
        }
    }

    #[test]
    fn recovery_finds_ground_between_images_even_when_every_read_ends_mid_image() {
        for opener in [b"\x1b_Gm=1;".as_slice(), b"\x1b]2;", b"\x1bPtmux;", b"\x1b^"] {
            for split_st in [false, true] {
                let mut screen = Screen::new(80, 24, 1 << 20);
                let mut relay = Relay::default();
                let mut prefix = b"before\r\n".to_vec();
                prefix.extend_from_slice(opener);
                prefix.extend(vec![b'A'; 70_000]);
                if split_st {
                    prefix.push(ESC);
                }
                let passed = relay.feed(&mut screen, &prefix);
                assert!(screen.continuation().is_none());
                let tail = if split_st { b"\\\x1b_Gm=1;AAAA".as_slice() } else { b"AA\x1b\\\x1b_Gm=1;AAAA" };
                let (out, recovered) = relay.feed_to_ground(&mut screen, tail);
                let (at, paint) = recovered.expect("ground inside the read, not at its end");
                assert_eq!([passed, out.clone()].concat(), [prefix, tail.to_vec()].concat());
                let mut viewer = Screen::new(80, 24, 1 << 20);
                viewer.write(b"\x1b_Gm=1;partial");
                viewer.write(b"\x18");
                viewer.write(&paint);
                viewer.write(&out[at..]);
                viewer.write(&relay.feed(&mut screen, b"AAAA\x1b\\\r\nafter"));
                let text = viewer.plain_text();
                assert!(text.contains("before") && text.contains("after"), "{text:?}");
                assert!(!text.contains("AAAA"), "image data leaked: {text:?}");
                assert!(screen.take_responses().is_empty(), "no core kitty acknowledgements");
            }
        }
    }

    #[test]
    fn recovery_keeps_status_reports_prompts_and_resets_on_both_sides_of_ground() {
        let mut screen = Screen::new(80, 24, 1 << 20);
        let mut relay = Relay::default();
        screen.write(b"\x1b]7501;state=work");
        let tail = b"ing:progress=5\x1b\\\x1b]133;A\x07\x1bc\x1b]7501;state=done\x1b\\";
        let (out, recovered) = relay.feed_to_ground(&mut screen, tail);
        let (at, _) = recovered.expect("ground inside the read");
        assert_eq!(at, b"ing:progress=5\x1b\\".len());
        assert_eq!(out, tail);
        let reports = screen.take_status_reports();
        let states: Vec<_> = reports.iter().map(|r| r.state).collect();
        assert_eq!(states, ["working", "prompt", "clear", "done"]);
        assert_eq!(reports[0].progress, Some(5));
    }

    #[test]
    fn a_cancelled_string_is_passed_on_at_once() {
        for input in [b"\x1b]2;t\x18after".as_slice(), b"\x1bPq\x1aafter", b"\x1b]11;?\x18after"] {
            let mut screen = Screen::new(80, 24, 1 << 20);
            let mut relay = Relay::default();
            assert_eq!(feed_bytewise(&mut relay, &mut screen, input), input);
            assert!(relay.idle());
        }
        let mut screen = Screen::new(80, 24, 1 << 20);
        let mut relay = Relay::default();
        assert_eq!(feed_bytewise(&mut relay, &mut screen, b"\x1bP$qm\x18after"), b"after");
    }

    #[test]
    fn a_bare_esc_ends_a_string_and_starts_the_next_sequence() {
        for split in [false, true] {
            for (input, expected) in [
                (b"\x1b]2;t\x1b[1mbold".as_slice(), b"\x1b]2;t\x1b[1mbold".as_slice()),
                (b"\x1b]2;t\x1b[c.", b"\x1b]2;t\x1b\\."),
                (b"\x1b]11;?\x1b[1m.", b"\x1b[1m."),
                (b"\x1b[1\x1b[c.", b"\x1b[1\x1b\\."),
            ] {
                let mut screen = Screen::new(80, 24, 1 << 20);
                let mut relay = Relay::default();
                let out =
                    if split { feed_bytewise(&mut relay, &mut screen, input) } else { relay.feed(&mut screen, input) };
                assert_eq!(String::from_utf8_lossy(&out), String::from_utf8_lossy(expected), "split={split}");
                assert!(relay.idle());
            }
        }
    }

    #[test]
    fn long_strings_pass_through_untouched() {
        let mut screen = Screen::new(80, 24, 1 << 20);
        let mut relay = Relay::default();
        let long = format!("\x1b]52;c;{}?\x07after", "A".repeat(2000));
        let out = feed_bytewise(&mut relay, &mut screen, long.as_bytes());
        assert_eq!(out, long.as_bytes());
    }

    /// Feeds the reads; returns what viewers got and the core's screen. A viewer
    /// that answers too would make the program see an answer twice.
    fn relayed(reads: &[&[u8]]) -> (Vec<u8>, Screen) {
        let mut screen = Screen::new(80, 24, 1 << 20);
        let mut relay = Relay::default();
        let out: Vec<u8> = reads.iter().flat_map(|r| relay.feed(&mut screen, r)).collect();
        let mut viewer = Screen::new(80, 24, 1 << 20);
        viewer.write(&out);
        let input = || String::from_utf8_lossy(&reads.concat()).into_owned();
        assert!(relay.idle(), "held back: {:?}", input());
        assert!(viewer.take_responses().is_empty(), "answered twice: {:?}", input());
        assert_eq!(viewer.plain_text(), screen.plain_text(), "{:?}", input());
        assert_eq!(viewer.title(), screen.title(), "{:?}", input());
        (out, screen)
    }

    /// The input whole, cut in two at every position, and byte by byte.
    fn every_split(input: &[u8]) -> Vec<Vec<&[u8]>> {
        let mut all: Vec<Vec<&[u8]>> = (0..input.len()).map(|at| vec![&input[..at], &input[at..]]).collect();
        all.push(input.chunks(1).collect());
        all
    }

    #[test]
    fn viewers_get_exactly_the_input_without_a_query_however_it_is_read() {
        for (input, text, title) in [
            ("", "", ""),
            ("\x1b\x18a", "a", ""),
            ("\x1b\x1aa", "a", ""),
            ("\x1b[31\x18ma", "ma", ""),
            ("\x1b[\x1aca", "ca", ""),
            ("\x1b[31\x1b[1ma", "a", ""),
            ("\x1b[\x1b\\a", "a", ""),
            ("\x1b[3\x1b]2;t\x07a", "a", "t"),
            ("\x1b]\x18a", "a", ""),
            ("\x1bP\x1aa", "a", ""),
            ("\x1b]\x1b\\a", "a", ""),
            ("\x1bP\x1b\\a", "a", ""),
            ("\x1b\x1b\\a", "a", ""),
            ("\x1b\x1b\x1b[1ma", "a", ""),
            ("\x1b]2;t\x1b\x1b\\a", "a", "t"),
            ("\x1b]2;t\x1b\x18a", "a", "t"),
            ("\x1b]11;?\x18a", "a", ""),
            ("\x1b]2;one\x1b]2;two\x1bPq\x1b]2;three\x07a", "a", "three"),
            ("\x1b]2;\u{dc}ber \u{5708}\x07a", "a", "\u{dc}ber \u{5708}"),
            ("\x1b]2;\u{dc}\x1b[1ma\u{dc}", "a\u{dc}", "\u{dc}"),
        ] {
            for reads in every_split(input.as_bytes()) {
                let (out, mut screen) = relayed(&reads);
                assert_eq!(String::from_utf8_lossy(&out), input);
                assert!(screen.take_responses().is_empty(), "{input:?}");
                assert_eq!((screen.plain_text().trim_end(), screen.title().as_str()), (text, title), "{input:?}");
            }
        }
    }

    #[test]
    fn an_answered_query_after_cut_off_sequences_never_reaches_viewers() {
        for (input, expected) in [
            ("\x1b\x1b[c.", "\x1b\x1b\\."),
            ("\x1b[1\x1b[c.", "\x1b[1\x1b\\."),
            ("\x1b[\x1b]11;?\x07.", "\x1b[\x1b\\."),
            ("\x1b[1\x1b]2;t\x1b[c.", "\x1b[1\x1b]2;t\x1b\\."),
            ("\x1b]\x1b[c.", "\x1b]\x1b\\."),
            ("\x1bPq\x1b[6n.", "\x1bPq\x1b\\."),
            ("\x1b]2;t\x18\x1b[c.", "\x1b]2;t\x18."),
            ("\x1b[1\x18\x1b[c.", "\x1b[1\x18."),
            ("\x1b]2;a\x1b]2;b\x1b]2;c\x1b[c.", "\x1b]2;a\x1b]2;b\x1b]2;c\x1b\\."),
            // The title stays open across a dropped query that was itself cut off.
            ("\x1b]2;t\x1b]11;?\x1b[6n.", "\x1b]2;t\x1b\\."),
            ("\x1b]2;t\x1b]11;?\x1b[1m.", "\x1b]2;t\x1b[1m."),
            ("\x1b]11;?\x1b\x1b\\.", "\x1b\x1b\\."),
            ("\x1bP$qm\x1b[1m.", "\x1b[1m."),
            ("\x1bP$qm\x1b\\.", "."),
            // Not answered here, so the viewer may.
            ("\x1bP+q544e\x1b[1m.", "\x1bP+q544e\x1b[1m."),
            ("\x1bP+q544e\x1b[c.", "\x1bP+q544e\x1b\\."),
        ] {
            let mut bare = Screen::new(80, 24, 1 << 20);
            bare.write(input.as_bytes());
            let answers = bare.take_responses();
            for reads in every_split(input.as_bytes()) {
                let (out, mut screen) = relayed(&reads);
                assert_eq!(String::from_utf8_lossy(&out), expected, "{input:?}");
                assert_eq!(screen.take_responses(), answers, "each answered once: {input:?}");
                assert_eq!(screen.plain_text().trim_end(), ".", "{input:?}");
            }
        }
    }

    #[test]
    fn a_cancelled_query_is_never_answered_twice() {
        for query in ["\x1bP$qm", "\x1bP$q q", "\x1bP+q544e", "\x1b]11;?", "\x1b]2;t\x1bP$qm"] {
            for cancel in ["\x18", "\x1a"] {
                let input = format!("{query}{cancel}after");
                for reads in every_split(input.as_bytes()) {
                    let (_, screen) = relayed(&reads);
                    assert_eq!(screen.plain_text().trim_end(), "after", "{input:?}");
                }
            }
        }
    }

    #[test]
    fn a_sequence_may_end_right_at_the_length_limit() {
        for len in MAX_STRING - 1..=MAX_STRING + 2 {
            for opener in ["\x1b]2;", "\x1bPq"] {
                let string = format!("{opener}{}", "A".repeat(len - opener.len()));
                for end in ["\x18", "\x1a", "\x1b\\", "\x1b[1m", "\x1b\x1b\\", "\x1b\x18"] {
                    let input = format!("{string}{end}after");
                    for reads in [vec![input.as_bytes()], input.as_bytes().chunks(1).collect()] {
                        let (out, screen) = relayed(&reads);
                        assert!(out == input.as_bytes(), "{len} {end:?}");
                        assert_eq!(screen.plain_text().trim_end(), "after", "{len} {end:?}");
                    }
                }
                if len <= MAX_STRING {
                    let input = format!("{string}\x1b[cafter");
                    let (out, _) = relayed(&input.as_bytes().chunks(1).collect::<Vec<_>>());
                    assert!(out == format!("{string}\x1b\\after").as_bytes(), "{len}");
                }
            }
        }
        for len in MAX_CSI - 1..=MAX_CSI + 2 {
            for end in ["\x18", "\x1b[1m", "\x1b\\"] {
                let input = format!("\x1b[{}{end}after", "1".repeat(len - 2));
                let (out, screen) = relayed(&input.as_bytes().chunks(1).collect::<Vec<_>>());
                assert_eq!(String::from_utf8_lossy(&out), input);
                assert_eq!(screen.plain_text().trim_end(), "after", "{len} {end:?}");
            }
        }
    }

    #[test]
    fn an_image_and_a_status_report_right_after_a_cut_off_string_still_work() {
        for cut in ["\x1b]2;t\x18", "\x1b]2;t\x1a", "\x1b]2;t", "\x1bPq", "\x1b[1", "\x1b"] {
            let input = format!("{cut}\x1b_Gi=1,a=q,s=1,v=1,f=24;AAAA\x1b\\{cut}\x1b]7501;state=working\x1b\\.\x1b[6n");
            for reads in every_split(input.as_bytes()) {
                let mut screen = Screen::new(80, 24, 1 << 20);
                let mut relay = Relay::default();
                let out: Vec<u8> = reads.iter().flat_map(|r| relay.feed(&mut screen, r)).collect();
                assert_eq!(String::from_utf8_lossy(&out), input[..input.len() - 4]);
                let replies = screen.take_responses();
                assert_eq!(String::from_utf8_lossy(&replies), "\x1b[1;2R", "no image reply: {input:?}");
                let states: Vec<_> = screen.take_status_reports().iter().map(|r| r.state).collect();
                assert_eq!(states, ["working"], "{input:?}");
            }
        }
    }

    #[test]
    fn a_viewer_shows_what_the_core_shows_for_mixed_up_sequences() {
        let pieces = [
            "a",
            "b\u{dc}\u{5708}",
            "\r\n",
            "\\",
            "\x18",
            "\x1a",
            "\x1b",
            "\x1b\\",
            "\x1b[1m",
            "\x1b[",
            "\x1b[1",
            "\x1b[c",
            "\x1b[6n",
            "\x1b]",
            "\x1b]2;t\u{dc}",
            "\x1b]2;u\x07",
            "\x1b]11;?",
            "\x1b]11;?\x07",
            "\x1bPq",
            "\x1bP+q544e",
            "\x1bP$qm",
            "\x1b_Gi=1,q=2;AAAA\x1b\\",
            "\x1b]7501;state=working\x1b\\",
        ];
        let mut seed = 57u64;
        let mut below = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        for _ in 0..1000 {
            let mut input: String = (0..=below(10)).map(|_| pieces[below(pieces.len())]).collect();
            input.push_str(".\x1b\\end");
            let mut reads = Vec::new();
            let mut rest = input.as_bytes();
            while !rest.is_empty() {
                let (read, later) = rest.split_at(1 + below(rest.len().min(12)));
                reads.push(read);
                rest = later;
            }
            let (out, mut screen) = relayed(&reads);
            let mut bare = Screen::new(80, 24, 1 << 20);
            bare.write(input.as_bytes());
            let answers = screen.take_responses();
            assert_eq!(answers, bare.take_responses(), "{input:?}");
            assert_eq!(screen.plain_text(), bare.plain_text(), "{input:?}");
            assert_eq!(screen.take_status_reports().len(), bare.take_status_reports().len(), "{input:?}");
            if answers.is_empty() {
                assert_eq!(String::from_utf8_lossy(&out), input);
            }
        }
    }

    #[test]
    fn a_question_for_the_clipboard_never_reaches_viewers() {
        let pad = "\u{1}".repeat(600);
        for ask in [
            "\x1b]52;c;?\x07".to_string(),
            "\x1b]52;c;?\x1b\\".into(),
            "\x1b]52;;?\x07".into(),
            "\x1b]5\u{1}2;\nc;\r?\x07".into(),
            format!("\x1b]52;{pad}c;?\x07"),
            format!("\x1b]{pad}52;c;{pad}?\x1b\\"),
        ] {
            let input = format!("a{ask}b");
            let whole: Vec<&[u8]> = vec![input.as_bytes()];
            for reads in [whole, input.as_bytes().chunks(1).collect()] {
                assert_eq!(String::from_utf8_lossy(&relayed(&reads).0), "ab", "{:?}", &ask[..8]);
            }
        }
        // Another sequence cuts it off.
        for reads in every_split(b"a\x1b]52;c;?\x1b[31mb") {
            assert_eq!(String::from_utf8_lossy(&relayed(&reads).0), "a\x1b[31mb");
        }
    }

    #[test]
    fn setting_the_clipboard_and_other_strings_with_a_question_mark_pass() {
        for text in ["\x1b]52;c;aGk=\x07", "\x1b]52;c;\x07", "\x1b]52\x07", "\x1b]52;c;aGk?\x07", "\x1b]2;52;c;?\x07"] {
            let input = format!("a{text}b");
            for reads in every_split(input.as_bytes()) {
                assert_eq!(String::from_utf8_lossy(&relayed(&reads).0), input);
            }
        }
    }

    #[test]
    fn zeros_and_many_letters_do_not_bring_a_clipboard_question_to_viewers() {
        let (zeros, letters) = ("0".repeat(2000), "cpqs".repeat(500));
        let mut asks = vec![
            "\x1b]052;c;?\x07".to_string(),
            "\x1b]000052;;?\x1b\\".into(),
            format!("\x1b]{zeros}52;c;?\x07"),
            format!("\x1b]52;{letters};?\x1b\\"),
            format!("\x1b]{zeros}52;{letters};?\x07"),
            format!("\x1b]52;{letters};?\x18"),
        ];
        // Every byte of a question once lands right at the length limit.
        for n in MAX_STRING - 12..=MAX_STRING + 2 {
            for end in ["\x07", "\x1b\\"] {
                asks.push(format!("\x1b]52;{};?{end}", "c".repeat(n)));
                asks.push(format!("\x1b]{}52;c;?{end}", "0".repeat(n)));
            }
        }
        for ask in asks {
            let input = format!("a{ask}b\x1b]052;c;aGk=\x07c");
            for size in [1, 7, input.len()] {
                let (out, _) = relayed(&input.as_bytes().chunks(size).collect::<Vec<_>>());
                let start: String = ask.chars().take(12).collect();
                assert_eq!(
                    String::from_utf8_lossy(&out),
                    "ab\x1b]052;c;aGk=\x07c",
                    "{start:?}, {} bytes, {size} at a time",
                    ask.len()
                );
            }
        }
    }

    #[test]
    fn numbers_with_zeros_that_ask_nothing_pass_unchanged() {
        let data = "QUJD".repeat(500);
        for text in [
            "\x1b]052;c;aGk=\x07".to_string(),
            "\x1b]0052;c;\x1b\\".into(),
            "\x1b]052\x07".into(),
            "\x1b]02;title\x07".into(),
            "\x1b]00;what?\x07".into(),
            "\x1b]0520;c;?\x07".into(),
            "\x1b]520;c;?\x07".into(),
            format!("\x1b]52;c;{data}\x07"),
        ] {
            let input = format!("a{text}b");
            for size in [1, 7, input.len()] {
                let (out, _) = relayed(&input.as_bytes().chunks(size).collect::<Vec<_>>());
                assert_eq!(String::from_utf8_lossy(&out), input, "{size} at a time");
            }
        }
        // A long one may lose zeros that say nothing, never its text.
        let title = "x".repeat(600);
        let (out, _) = relayed(&[format!("a\x1b]0002;{title}\x07b").as_bytes()]);
        assert!(String::from_utf8_lossy(&out).ends_with(&format!("2;{title}\x07b")));
    }

    #[test]
    fn what_ends_long_selection_letters_is_never_lost() {
        for n in MAX_STRING - 12..=MAX_STRING + 2 {
            for end in ["\x1b\\", "\x1b[31m", "\x07"] {
                let input = format!("a\x1b]52;{}{end}b", "c".repeat(n));
                let mut screen = Screen::new(80, 24, 1 << 20);
                let mut relay = Relay::default();
                let out = feed_bytewise(&mut relay, &mut screen, input.as_bytes());
                assert!(relay.idle() && out.ends_with(format!("{end}b").as_bytes()), "{n} letters, then {end:?}");
                assert_eq!(screen.plain_text().trim_end(), "ab", "{n} letters, then {end:?}");
            }
        }
    }
}
