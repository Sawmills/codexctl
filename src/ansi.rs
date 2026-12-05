//! Shared ANSI terminal escape stripping for screen scraping, log
//! classification, and diagnostic sanitization.

/// Remove ANSI escape sequences (CSI, OSC, and lone two-byte escapes) while
/// keeping printable text and newlines intact.
pub fn strip_escapes(input: &str) -> String {
    strip(input, false)
}

/// Remove ANSI escape sequences and all ASCII/Unicode control characters so
/// untrusted wire text cannot inject terminal controls or log line breaks.
#[cfg(feature = "central-prototype")]
pub fn strip_escapes_and_controls(input: &str) -> String {
    strip(input, true)
}

fn strip(input: &str, drop_controls: bool) -> String {
    let bytes = input.as_bytes();
    let mut clean = String::with_capacity(input.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            0x1b => {
                index += 1;
                match bytes.get(index).copied() {
                    Some(b'[') => {
                        index += 1;
                        // CSI: parameters/intermediates until a final byte 0x40..=0x7E.
                        while let Some(byte) = bytes.get(index).copied() {
                            index += 1;
                            if (0x40..=0x7e).contains(&byte) {
                                break;
                            }
                        }
                    }
                    Some(b']') => {
                        index += 1;
                        // OSC: until BEL (0x07) or ST terminator (ESC \).
                        while index < bytes.len() {
                            if bytes[index] == 0x07 {
                                index += 1;
                                break;
                            }
                            if bytes[index] == 0x1b && bytes.get(index + 1) == Some(&b'\\') {
                                index += 2;
                                break;
                            }
                            index += 1;
                        }
                    }
                    Some(_) => {
                        index += input[index..].chars().next().map_or(1, char::len_utf8);
                    }
                    None => {}
                }
            }
            byte if drop_controls
                && (byte < 0x20 || byte == 0x7f || (0x80..=0x9f).contains(&byte)) =>
            {
                index += 1;
            }
            _ => {
                let character = input[index..].chars().next().expect("valid UTF-8");
                if !drop_controls || !character.is_control() {
                    clean.push(character);
                }
                index += character.len_utf8();
            }
        }
    }
    clean
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_escapes_removes_csi_osc_and_preserves_newlines() {
        let input = "\x1b[31merror\x1b[0m\n\x1b]0;title\x07ok\x1b]8;;https://x\x1b\\link";
        assert_eq!(strip_escapes(input), "error\noklink");
    }

    #[cfg(feature = "central-prototype")]
    #[test]
    fn strip_escapes_and_controls_drops_control_bytes() {
        let input = "\x1b[31mhi\x1b[0m\r\n\t\x7fok";
        assert_eq!(strip_escapes_and_controls(input), "hiok");
    }
}
