//! What a hostile program can and cannot put on the owner's terminal.

use pohunek_sandbox::filter::TerminalFilter;

fn filtered(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    TerminalFilter::default().filter(input, &mut out);
    out
}

/// `input` as one call and byte by byte, which must agree.
fn shown(input: &[u8]) -> String {
    let whole = filtered(input);
    let mut filter = TerminalFilter::default();
    let mut split = Vec::new();
    for byte in input {
        filter.filter(std::slice::from_ref(byte), &mut split);
    }
    assert_eq!(whole, split, "{input:?} split differently");
    String::from_utf8(whole).expect("the filter emits UTF-8")
}

#[test]
fn an_agents_screen_passes_unchanged() {
    for sequence in [
        "plain text, Příliš žluťoučký kůň 🐎\r\n",
        "\x1b[1;38;5;208mcolour\x1b[0m\x1b[2J\x1b[10;5H\x1b[K\x1b[?25l\x1b[?1049h",
        "\x1b[c\x1b[>c\x1b[6n\x1b[?u\x1b[>1u\x1b[<u\x1b[?2004h\x1b[?2026$p\x1b[4 q",
        "\x1b[18t\x1b[22;0t\x1b7\x1b8\x1b=\x1b>\x1b(B\x1bM\x07",
        "\x1b]0;a title\x1b\\\x1b]11;?\x1b\\\x1b]10;rgb:ff/00/00\x1b\\\x1b]104\x1b\\",
        "\x1b]8;;https://example.org/a\x1b\\link\x1b]8;;\x1b\\",
        "\x1b]9;4;1;42\x1b\\\x1b]7501;state=busy\x1b\\",
    ] {
        assert_eq!(shown(sequence.as_bytes()), sequence);
    }
}

#[test]
fn what_reaches_beyond_the_screen_is_dropped() {
    for (case, hostile) in [
        ("clipboard write", "\x1b]52;c;aGk=\x07"),
        ("clipboard query", "\x1b]52;c;?\x1b\\"),
        ("kitty clipboard", "\x1b]5522;type=write\x1b\\"),
        ("notification", "\x1b]9;you won\x07"),
        ("urxvt notification", "\x1b]777;notify;a;b\x07"),
        ("working directory", "\x1b]7;file:///etc\x07"),
        ("iterm command", "\x1b]1337;SetUserVar=a=b\x07"),
        ("shell marks", "\x1b]133;A\x07"),
        ("file link", "\x1b]8;;file:///etc/passwd\x1b\\"),
        ("script link", "\x1b]8;id=1;javascript:alert(1)\x1b\\"),
        ("title report", "\x1b[21t"),
        ("window move", "\x1b[3;0;0t"),
        ("tmux passthrough", "\x1bPtmux;\x1b\x1b]52;c;aGk=\x07\x1b\\"),
        ("status string query", "\x1bP$qm\x1b\\"),
        ("kitty image", "\x1b_Gf=100;AAAA\x1b\\"),
        ("privacy message", "\x1b^secret\x1b\\"),
        ("media copy", "\x1b[5i"),
        ("unknown escape", "\x1bZ"),
        ("8-bit introducers", "\u{9d}\u{9b}\u{90}"),
        ("null and enquiry", "\x00\x05\x7f"),
    ] {
        let input = format!("a{hostile}b");
        let out = shown(input.as_bytes());
        assert!(
            out.starts_with('a') && out.ends_with('b') && !out.contains('\x1b'),
            "{case}: {out:?}"
        );
    }
}

#[test]
fn a_broken_or_endless_sequence_gives_nothing_away() {
    // A command that hides another one in itself.
    assert_eq!(shown(b"\x1b]0;x\x1b]52;c;aGk=\x07y"), "y");
    // Aborted sequences leave only the text after them.
    assert_eq!(shown(b"\x1b]52;c;aGk=\x18ok\x1b[21\x1at"), "okt");
    // Bytes that are no character do not reach the terminal.
    assert_eq!(
        shown(b"\x9d52;c;x\x07\xc3(\xf0\x9f"),
        "\u{fffd}52;c;x\x07\u{fffd}("
    );
    // Overlong sequences are dropped whole, and the text after them stays.
    let long_title = format!("\x1b]0;{}\x07after", "t".repeat(10_000));
    assert_eq!(shown(long_title.as_bytes()), "after");
    let long_control = format!("\x1b[{}mafter", "1;".repeat(100));
    assert_eq!(shown(long_control.as_bytes()), "after");
    // A title keeps no more than its limit.
    let title = format!("\x1b]2;{}\x07", "t".repeat(1000));
    assert_eq!(shown(title.as_bytes()).len(), "\x1b]2;\x1b\\".len() + 256);
    // A sequence that never ends holds nothing back that could be replayed.
    assert_eq!(shown(b"seen\x1b]52;c;never"), "seen");
}
