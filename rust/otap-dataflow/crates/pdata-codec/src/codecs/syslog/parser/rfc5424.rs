// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use crate::codecs::syslog::parser::ParseError;

/// RFC 5424 message structure
#[derive(Debug, Clone, PartialEq)]
pub struct Rfc5424Message<'a> {
    pub(super) priority: crate::codecs::syslog::parser::Priority,
    pub(super) version: u8,
    pub(super) timestamp: Option<&'a [u8]>,
    pub(super) hostname: Option<&'a [u8]>,
    pub(super) app_name: Option<&'a [u8]>,
    pub(super) proc_id: Option<&'a [u8]>,
    pub(super) msg_id: Option<&'a [u8]>,
    pub(super) structured_data: Option<&'a [u8]>,
    pub(super) message: Option<&'a [u8]>,
    pub(super) input: &'a [u8],
}

/// Parse an RFC 5424 message given a pre-parsed priority and the remaining bytes after `>`.
pub(super) fn parse_rfc5424<'a>(
    priority: crate::codecs::syslog::parser::Priority,
    mut remaining: &'a [u8],
    input: &'a [u8],
) -> Result<Rfc5424Message<'a>, ParseError> {
    // Check if we have anything after priority
    if remaining.is_empty() {
        return Err(ParseError::InvalidVersion);
    }

    // Parse version: 1-3 ASCII digits terminated by space, directly from bytes.
    let version_end = remaining
        .iter()
        .position(|&b| b == b' ')
        .ok_or(ParseError::InvalidVersion)?;

    if version_end == 0 {
        return Err(ParseError::InvalidVersion);
    }

    let mut version: u8 = 0;
    for &b in &remaining[..version_end] {
        if !b.is_ascii_digit() {
            return Err(ParseError::InvalidVersion);
        }
        version = version
            .checked_mul(10)
            .and_then(|v| v.checked_add(b - b'0'))
            .ok_or(ParseError::InvalidVersion)?;
    }

    // Safe slice: we know version_end < remaining.len()
    remaining = &remaining[version_end + 1..];

    // Helper function to parse next field
    let parse_field = |s: &'a [u8]| -> (&'a [u8], &'a [u8]) {
        if let Some(pos) = s.iter().position(|&b| b == b' ') {
            let field = &s[..pos];
            let rest = if pos + 1 < s.len() {
                &s[pos + 1..]
            } else {
                b""
            };
            (if field == b"-" { b"" } else { field }, rest)
        } else {
            (if s == b"-" { b"" } else { s }, b"")
        }
    };

    // Parse timestamp
    let (timestamp, rest) = parse_field(remaining);
    let timestamp = if timestamp.is_empty() {
        None
    } else {
        Some(timestamp)
    };
    remaining = rest;

    // Parse hostname
    let (hostname, rest) = parse_field(remaining);
    let hostname = if hostname.is_empty() {
        None
    } else {
        Some(hostname)
    };
    remaining = rest;

    // Parse app-name
    let (app_name, rest) = parse_field(remaining);
    let app_name = if app_name.is_empty() {
        None
    } else {
        Some(app_name)
    };
    remaining = rest;

    // Parse procid
    let (proc_id, rest) = parse_field(remaining);
    let proc_id = if proc_id.is_empty() {
        None
    } else {
        Some(proc_id)
    };
    remaining = rest;

    // Parse msgid
    let (msg_id, rest) = parse_field(remaining);
    let msg_id = if msg_id.is_empty() {
        None
    } else {
        Some(msg_id)
    };
    remaining = rest;

    // Parse structured data and message
    let (structured_data, mut message) = parse_structured_data(remaining);

    // Strip UTF-8 BOM if present at the beginning of the message
    // UTF-8 BOM is the byte sequence 0xEF 0xBB 0xBF
    message = message.map(|msg| {
        if msg.len() >= 3 && msg.starts_with(&[0xEF, 0xBB, 0xBF]) {
            &msg[3..]
        } else {
            msg
        }
    });

    Ok(Rfc5424Message {
        priority,
        version,
        timestamp,
        hostname,
        app_name,
        proc_id,
        msg_id,
        structured_data,
        message,
        input,
    })
}

/// RFC 5424 names are 1 to 32 printable ASCII bytes and can contain '['.
fn after_sd_name(input: &[u8]) -> Option<&[u8]> {
    let len = input
        .iter()
        .take(32)
        .take_while(|&&byte| byte.is_ascii_graphic() && !matches!(byte, b'=' | b']' | b'"'))
        .count();
    (len != 0).then_some(&input[len..])
}

/// Returns the input remaining after one structured-data element.
/// If the element doesn't match the expected format, returns `None` so the caller can count brackets instead.
fn after_rfc_element(input: &[u8]) -> Option<&[u8]> {
    let mut rest = after_sd_name(input.strip_prefix(b"[")?)?;
    // Each parameter starts with a space. A '[' can be part of the ID or parameter name.
    while let Some(param) = rest.strip_prefix(b" ") {
        let value = after_sd_name(param)?.strip_prefix(b"=\"")?;
        let mut bytes = value.iter();
        // A backslash escapes only a quote, a backslash, or ']'. Otherwise it is literal.
        loop {
            match bytes.next()? {
                b'"' => break,
                b'\\' if matches!(bytes.as_slice().first(), Some(b'"' | b'\\' | b']')) => {
                    let _ = bytes.next();
                }
                b']' => return None,
                _ => (),
            }
        }
        rest = bytes.as_slice();
        // The text between the quotes must be valid UTF-8.
        let _ = std::str::from_utf8(&value[..value.len() - rest.len() - 1]).ok()?;
    }
    rest.strip_prefix(b"]")
}

fn rfc_elements_len(input: &[u8]) -> Option<usize> {
    let mut rest = after_rfc_element(input)?;
    while rest.starts_with(b"[") {
        rest = after_rfc_element(rest)?;
    }
    matches!(rest.first(), None | Some(b' ')).then_some(input.len() - rest.len())
}

/// Skip brackets inside quotes. In `[id k="[x\]"]`, only the final `]` closes
/// the element. An escaped quote does not end the value.
fn next_unquoted_bracket(bytes: &mut std::slice::Iter<'_, u8>) -> Option<u8> {
    while let Some(&byte) = bytes.next() {
        match byte {
            b'[' | b']' => return Some(byte),
            b'"' => loop {
                match bytes.next()? {
                    b'"' => break,
                    b'\\' => {
                        let _ = bytes.next()?;
                    }
                    _ => (),
                }
            },
            _ => (),
        }
    }
    None
}

/// `[one][two]` is one field. In `[one] [two]`, the message starts with `[two]`.
/// Only check the element syntax when another `[` appears outside quotes: it may
/// belong to a name, as in `[a[b]`. If the syntax is invalid, count brackets to
/// keep malformed input such as `[a[b broken] tail]` together.
fn structured_data_end(input: &[u8]) -> usize {
    let mut element = input;
    loop {
        let mut bytes = element[1..].iter();
        match next_unquoted_bracket(&mut bytes) {
            Some(b']') => (),
            Some(_) => {
                if let Some(len) = rfc_elements_len(element) {
                    return input.len() - element.len() + len;
                }
                let mut depth = 2usize;
                while depth != 0 {
                    match next_unquoted_bracket(&mut bytes) {
                        Some(b'[') => depth += 1,
                        Some(_) => depth -= 1,
                        None => return input.len(),
                    }
                }
            }
            None => return input.len(),
        }
        let tail = bytes.as_slice();
        if !tail.starts_with(b"[") {
            return input.len() - tail.len();
        }
        element = tail;
    }
}

pub(crate) fn parse_structured_data(remaining: &[u8]) -> (Option<&[u8]>, Option<&[u8]>) {
    if remaining.is_empty() {
        (None, None)
    } else if remaining.starts_with(b"-") {
        let message = remaining.splitn(2, |&byte| byte == b' ').nth(1);
        (None, message)
    } else if remaining.starts_with(b"[") {
        let (sd, tail) = remaining.split_at(structured_data_end(remaining));
        (
            Some(sd),
            (!tail.is_empty()).then(|| tail.strip_prefix(b" ").unwrap_or(tail)),
        )
    } else {
        (None, Some(remaining))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codecs::syslog::parser::parse;
    use crate::codecs::syslog::parser::parsed_message::ParsedSyslogMessage;

    /// Helper: parse through the production `parse()` entry point and unwrap the
    /// RFC 5424 variant, panicking if a different variant (or error) is returned.
    fn expect_rfc5424(input: &[u8]) -> Rfc5424Message<'_> {
        match parse(input).expect("parse() returned an error") {
            ParsedSyslogMessage::Rfc5424(msg) => msg,
            other => panic!("expected Rfc5424 variant, got {other:?}"),
        }
    }

    #[test]
    fn test_rfc5424_parsing() {
        let input = b"<34>1 2003-10-11T22:14:15.003Z mymachine.example.com su - ID47 - 'su root' failed for lonvick on /dev/pts/8";
        let result = expect_rfc5424(input);

        assert_eq!(result.priority.facility, 4);
        assert_eq!(result.priority.severity, 2);
        assert_eq!(result.version, 1);
        assert_eq!(
            result.timestamp,
            Some(b"2003-10-11T22:14:15.003Z".as_slice())
        );
        assert_eq!(result.hostname, Some(b"mymachine.example.com".as_slice()));
        assert_eq!(result.app_name, Some(b"su".as_slice()));
        assert_eq!(result.proc_id, None);
        assert_eq!(result.msg_id, Some(b"ID47".as_slice()));
        assert_eq!(result.structured_data, None);
        assert_eq!(
            result.message,
            Some(b"'su root' failed for lonvick on /dev/pts/8".as_slice())
        );
    }

    #[test]
    fn test_rfc5424_with_actual_utf8_bom() {
        // Test with actual UTF-8 BOM (0xEF 0xBB 0xBF) at start of message
        // This represents Example 1 from RFC 5424 Section 6.5
        let mut input =
            b"<34>1 2003-10-11T22:14:15.003Z mymachine.example.com su - ID47 - ".to_vec();
        input.extend_from_slice(&[0xEF, 0xBB, 0xBF]); // UTF-8 BOM
        input.extend_from_slice(b"'su root' failed for lonvick on /dev/pts/8");

        let result = expect_rfc5424(&input);

        assert_eq!(result.priority.facility, 4);
        assert_eq!(result.priority.severity, 2);
        assert_eq!(result.version, 1);
        assert_eq!(
            result.timestamp,
            Some(b"2003-10-11T22:14:15.003Z".as_slice())
        );
        assert_eq!(result.hostname, Some(b"mymachine.example.com".as_slice()));
        assert_eq!(result.app_name, Some(b"su".as_slice()));
        assert_eq!(result.proc_id, None);
        assert_eq!(result.msg_id, Some(b"ID47".as_slice()));
        assert_eq!(result.structured_data, None);
        // Message should have BOM stripped
        assert_eq!(
            result.message,
            Some(b"'su root' failed for lonvick on /dev/pts/8".as_slice())
        );
    }

    #[test]
    fn test_structured_data_rfc5424() {
        let input = b"<165>1 2003-08-24T05:14:15.000003-07:00 192.0.2.1 myproc 8710 - [exampleSDID@32473 iut=\"3\" eventSource=\"Application\" eventID=\"1011\"] An application event log entry";
        let result = expect_rfc5424(input);

        assert_eq!(
            result.structured_data,
            Some(
                b"[exampleSDID@32473 iut=\"3\" eventSource=\"Application\" eventID=\"1011\"]"
                    .as_slice()
            )
        );
        assert_eq!(
            result.message,
            Some(b"An application event log entry".as_slice())
        );
    }

    #[test]
    fn test_structured_data_with_actual_utf8_bom() {
        // Test with actual UTF-8 BOM after structured data
        // This represents Example 3 from RFC 5424 Section 6.5
        let mut input = b"<165>1 2003-10-11T22:14:15.003Z mymachine.example.com evntslog - ID47 [exampleSDID@32473 iut=\"3\" eventSource=\"Application\" eventID=\"1011\"] ".to_vec();
        input.extend_from_slice(&[0xEF, 0xBB, 0xBF]); // UTF-8 BOM
        input.extend_from_slice(b"An application event log entry...");

        let result = expect_rfc5424(&input);

        assert_eq!(
            result.structured_data,
            Some(
                b"[exampleSDID@32473 iut=\"3\" eventSource=\"Application\" eventID=\"1011\"]"
                    .as_slice()
            )
        );
        // Message should have BOM stripped
        assert_eq!(
            result.message,
            Some(b"An application event log entry...".as_slice())
        );
    }

    #[test]
    fn test_rfc5424_minimal_message() {
        // Minimal valid RFC 5424 message
        let input = b"<34>1 - - - - - -";
        let result = expect_rfc5424(input);

        assert_eq!(result.version, 1);
        assert_eq!(result.timestamp, None);
        assert_eq!(result.hostname, None);
        assert_eq!(result.app_name, None);
        assert_eq!(result.proc_id, None);
        assert_eq!(result.msg_id, None);
        assert_eq!(result.structured_data, None);
        assert_eq!(result.message, None);
    }

    #[test]
    fn test_rfc5424_only_structured_data() {
        let input = b"<34>1 2003-10-11T22:14:15.003Z host app proc msgid [id@123 key=\"value\"]";
        let result = expect_rfc5424(input);

        assert_eq!(result.priority.facility, 4);
        assert_eq!(result.priority.severity, 2);
        assert_eq!(result.version, 1);
        assert_eq!(
            result.timestamp,
            Some(b"2003-10-11T22:14:15.003Z".as_slice())
        );
        assert_eq!(result.hostname, Some(b"host".as_slice()));
        assert_eq!(result.app_name, Some(b"app".as_slice()));
        assert_eq!(result.proc_id, Some(b"proc".as_slice()));
        assert_eq!(result.msg_id, Some(b"msgid".as_slice()));
        assert_eq!(
            result.structured_data,
            Some(b"[id@123 key=\"value\"]".as_slice())
        );
        assert_eq!(result.message, None);
    }

    #[test]
    fn test_rfc5424_multiple_structured_data() {
        let input = b"<34>1 - - - - - [id1@123 key1=\"val1\"][id2@456 key2=\"val2\"] Message text";
        let result = expect_rfc5424(input);

        assert_eq!(result.priority.facility, 4);
        assert_eq!(result.priority.severity, 2);
        assert_eq!(result.version, 1);
        assert_eq!(result.timestamp, None);
        assert_eq!(result.hostname, None);
        assert_eq!(result.app_name, None);
        assert_eq!(result.proc_id, None);
        assert_eq!(result.msg_id, None);
        // Now correctly captures all structured data elements
        assert_eq!(
            result.structured_data,
            Some(b"[id1@123 key1=\"val1\"][id2@456 key2=\"val2\"]".as_slice())
        );
        assert_eq!(result.message, Some(b"Message text".as_slice()));
    }

    /// Scenario: A message can follow `-`, one element, or several adjacent elements.
    /// Guarantees: Only the separator space is removed. An empty message is different from no message.
    #[test]
    fn rfc5424_boundary_matrix() {
        let mut fields = vec!["-".to_owned()];
        for id in [
            "meta@32473",
            "meta[app@32473",
            "1234567890123456789012345[@32473",
        ] {
            let mut params = vec![String::new()];
            for name in ["k", "[", "k[", "1234567890123456789012345678901["] {
                for value in [
                    "",
                    "[",
                    "a b",
                    r#"\""#,
                    r"\\",
                    r"\]",
                    r"bad\q",
                    "\u{20ac}\0",
                ] {
                    params.push(format!(r#" {name}="{value}""#));
                    params.push(format!(r#" first="v" {name}="{value}""#));
                }
            }
            for param in params {
                for (prefix, suffix) in [
                    ("", ""),
                    ("[origin]", ""),
                    ("", "[origin]"),
                    ("[timeQuality]", "[origin]"),
                ] {
                    fields.push(format!("{prefix}[{id}{param}]{suffix}"));
                }
            }
        }
        let mut bodies: Vec<&[u8]> = vec![
            b"",
            b" [WARN]retry",
            b"[id][next]",
            b"  ",
            b"\xef\xbb\xbf",
            b"\xef\xbb\xbf[WARN]",
        ];
        let octets: Vec<_> = (u8::MIN..=u8::MAX).map(|byte| [byte]).collect();
        bodies.extend(octets.iter().map(<[_; 1]>::as_slice));
        for field in fields {
            let sd = (field != "-").then_some(field.as_bytes());
            let mut wire = field.as_bytes().to_vec();
            assert_eq!(parse_structured_data(&wire), (sd, None), "{field}");
            wire.push(b' ');
            for &body in &bodies {
                wire.truncate(field.len() + 1);
                wire.extend_from_slice(body);
                assert_eq!(
                    parse_structured_data(&wire),
                    (sd, Some(body)),
                    "{field} {body:?}"
                );
            }
        }
    }

    /// Scenario: Each field from section 6.3.5 follows the same header. Example 5 uses a sample signature.
    /// Guarantees: A space between elements starts the message. The malformed field in example 4 stays unchanged.
    #[test]
    fn rfc5424_section_6_3_5_examples() {
        let event = r#"[exampleSDID@32473 iut="3" eventSource="Application" eventID="1011"]"#;
        let priority = r#"[examplePriority@32473 class="high"]"#;
        let malformed = format!(
            r#"[ exampleSDID@32473 iut="3" eventSource="Application" eventID="1011"]{priority}"#
        );
        let signature_completion = r#"[sigSig ver="1" rsID="1234" signature="sample"]"#;
        let adjacent = format!("{event}{priority}");
        let spaced = format!("{event} {priority}");

        for (example, wire_tail, sd, message) in [
            (1, event, event, None),
            (2, adjacent.as_str(), adjacent.as_str(), None),
            (3, spaced.as_str(), event, Some(priority)),
            (4, malformed.as_str(), malformed.as_str(), None),
            (5, signature_completion, signature_completion, None),
        ] {
            let wire = format!("<34>1 - - - - - {wire_tail}");
            let result = expect_rfc5424(wire.as_bytes());
            assert_eq!(
                result.structured_data,
                Some(sd.as_bytes()),
                "example {example}"
            );
            assert_eq!(
                result.message,
                message.map(str::as_bytes),
                "example {example}"
            );
        }
    }

    /// Scenario: Section 6.5 example 2 has a message without a BOM. Example 4 has no message.
    /// Guarantees: The parser returns the text in example 2 and no message in example 4.
    #[test]
    fn rfc5424_section_6_5_unmarked_and_absent_messages() {
        let unmarked = expect_rfc5424(b"<165>1 2003-08-24T05:14:15.000003-07:00 192.0.2.1 myproc 8710 - - %% It's time to make the do-nuts.");
        assert_eq!(unmarked.structured_data, None);
        assert_eq!(
            unmarked.message,
            Some(b"%% It's time to make the do-nuts.".as_slice())
        );

        let sd = r#"[exampleSDID@32473 iut="3" eventSource="Application" eventID="1011"][examplePriority@32473 class="high"]"#;
        let wire =
            format!("<165>1 2003-10-11T22:14:15.003Z mymachine.example.com evntslog - ID47 {sd}");
        let absent = expect_rfc5424(wire.as_bytes());
        assert_eq!(absent.structured_data, Some(sd.as_bytes()));
        assert_eq!(absent.message, None);
    }

    /// Scenario: Section 6.2.3.1 gives four valid timestamps and one invalid nine-digit fractional second.
    /// Guarantees: The parser returns each timestamp as written, even the invalid one.
    #[test]
    fn rfc5424_timestamp_examples() {
        for timestamp in [
            "1985-04-12T23:20:50.52Z",
            "1985-04-12T19:20:50.52-04:00",
            "2003-10-11T22:14:15.003Z",
            "2003-08-24T05:14:15.000003-07:00",
            "2003-08-24T05:14:15.000000003-07:00",
        ] {
            let wire = format!("<0>1 {timestamp} - - - - -");
            let parsed = expect_rfc5424(wire.as_bytes());
            assert_eq!(parsed.timestamp, Some(timestamp.as_bytes()));
        }
    }

    /// Scenario: Sections 7.1.4 and 7.2.5 show time quality and an origin with two IP addresses.
    /// Guarantees: The parser keeps both IP addresses and returns `text` as the message.
    #[test]
    fn rfc5424_registered_element_examples() {
        for sd in [
            r#"[timeQuality tzKnown="0" isSynced="0"]"#,
            r#"[timeQuality tzKnown="1" isSynced="1"]"#,
            r#"[timeQuality tzKnown="1" isSynced="1" syncAccuracy="60000000"]"#,
            r#"[origin ip="192.0.2.1" ip="192.0.2.129"]"#,
        ] {
            let wire = format!("<165>1 - - - - - {sd} text");
            let parsed = expect_rfc5424(wire.as_bytes());
            assert_eq!(parsed.structured_data, Some(sd.as_bytes()));
            assert_eq!(parsed.message, Some(b"text".as_slice()));
        }
    }

    /// Scenario: A space separates two apparent elements, as in RFC 5424 section 6.3.5 example 3.
    /// Guarantees: Only the first element is structured data; the remaining bytes are the message.
    #[test]
    fn test_rfc5424_multiple_structured_data_with_spaces() {
        let input = b"<34>1 - - - - - [id1@123 key1=\"val1\"] [id2@456 key2=\"val2\"] [id3@789 key3=\"val3\"] Message text";
        let result = expect_rfc5424(input);

        assert_eq!(result.priority.facility, 4);
        assert_eq!(result.priority.severity, 2);
        assert_eq!(result.version, 1);
        assert_eq!(result.timestamp, None);
        assert_eq!(result.hostname, None);
        assert_eq!(result.app_name, None);
        assert_eq!(result.proc_id, None);
        assert_eq!(result.msg_id, None);
        assert_eq!(
            result.structured_data,
            Some(b"[id1@123 key1=\"val1\"]".as_slice())
        );
        assert_eq!(
            result.message,
            Some(b"[id2@456 key2=\"val2\"] [id3@789 key3=\"val3\"] Message text".as_slice())
        );
    }

    #[test]
    fn test_rfc5424_escaped_characters_in_structured_data() {
        let input = b"<34>1 - - - - - [id@123 key=\"val\\\"ue with \\] and \\\\ chars\"] Message";
        // This should handle escaped quotes, brackets, and backslashes
        let msg = expect_rfc5424(input);

        assert_eq!(msg.priority.facility, 4);
        assert_eq!(msg.priority.severity, 2);
        assert_eq!(msg.version, 1);
        assert_eq!(msg.timestamp, None);
        assert_eq!(msg.hostname, None);
        assert_eq!(msg.app_name, None);
        assert_eq!(msg.proc_id, None);
        assert_eq!(msg.msg_id, None);
        // Parser correctly handles escaped characters in structured data
        // The escaped bracket \] doesn't end the structured data element
        assert_eq!(
            msg.structured_data,
            Some(b"[id@123 key=\"val\\\"ue with \\] and \\\\ chars\"]".as_slice())
        );
        assert_eq!(msg.message, Some(b"Message".as_slice()));
    }

    #[test]
    fn test_rfc5424_field_length_limits() {
        // Test with very long hostname (over 255 chars)
        let long_hostname = "a".repeat(300);
        let input =
            format!("<34>1 2003-10-11T22:14:15.003Z {long_hostname} app proc msgid - Message");
        // Should either truncate or reject based on RFC compliance level desired
        let msg = expect_rfc5424(input.as_bytes());

        assert_eq!(msg.priority.facility, 4);
        assert_eq!(msg.priority.severity, 2);
        assert_eq!(msg.version, 1);
        assert_eq!(msg.timestamp, Some(b"2003-10-11T22:14:15.003Z".as_slice()));
        assert_eq!(msg.hostname, Some(long_hostname.as_bytes()));
        assert_eq!(msg.app_name, Some(b"app".as_slice()));
        assert_eq!(msg.proc_id, Some(b"proc".as_slice()));
        assert_eq!(msg.msg_id, Some(b"msgid".as_slice()));
        assert_eq!(msg.structured_data, None);
        assert_eq!(msg.message, Some(b"Message".as_slice()));
    }

    #[test]
    fn test_rfc5424_invalid_characters() {
        // Test hostname with invalid characters
        let input = b"<34>1 2003-10-11T22:14:15.003Z host[name] app proc msgid - Message";
        // Should handle or reject invalid characters in hostname
        // Current implementation is permissive
        let msg = expect_rfc5424(input);

        assert_eq!(msg.priority.facility, 4);
        assert_eq!(msg.priority.severity, 2);
        assert_eq!(msg.version, 1);
        assert_eq!(msg.timestamp, Some(b"2003-10-11T22:14:15.003Z".as_slice()));
        assert_eq!(msg.hostname, Some(b"host[name]".as_slice()));
        assert_eq!(msg.app_name, Some(b"app".as_slice()));
        assert_eq!(msg.proc_id, Some(b"proc".as_slice()));
        assert_eq!(msg.msg_id, Some(b"msgid".as_slice()));
        assert_eq!(msg.structured_data, None);
        assert_eq!(msg.message, Some(b"Message".as_slice()));
    }

    #[test]
    fn test_rfc5424_multi_digit_version() {
        let input = b"<34>10 2003-10-11T22:14:15.003Z host app proc msgid - Message";
        let result = expect_rfc5424(input);

        assert_eq!(result.priority.facility, 4);
        assert_eq!(result.priority.severity, 2);
        assert_eq!(result.version, 10);
        assert_eq!(
            result.timestamp,
            Some(b"2003-10-11T22:14:15.003Z".as_slice())
        );
        assert_eq!(result.hostname, Some(b"host".as_slice()));
        assert_eq!(result.app_name, Some(b"app".as_slice()));
        assert_eq!(result.proc_id, Some(b"proc".as_slice()));
        assert_eq!(result.msg_id, Some(b"msgid".as_slice()));
        assert_eq!(result.structured_data, None);
        assert_eq!(result.message, Some(b"Message".as_slice()));
    }

    #[test]
    fn test_byte_slice_to_string_conversion() {
        // Test showing how consumers can convert byte slices to strings when needed
        let input = b"<34>1 2003-10-11T22:14:15.003Z mymachine.example.com su - ID47 - 'su root' failed for lonvick on /dev/pts/8";
        let result = expect_rfc5424(input);

        // Test direct access to byte slices
        assert_eq!(
            result.timestamp,
            Some(b"2003-10-11T22:14:15.003Z".as_slice())
        );
        assert_eq!(result.hostname, Some(b"mymachine.example.com".as_slice()));

        // Test conversion to strings using std::str::from_utf8
        assert_eq!(
            std::str::from_utf8(result.timestamp.unwrap()).unwrap(),
            "2003-10-11T22:14:15.003Z"
        );
        assert_eq!(
            std::str::from_utf8(result.hostname.unwrap()).unwrap(),
            "mymachine.example.com"
        );
        assert_eq!(std::str::from_utf8(result.app_name.unwrap()).unwrap(), "su");
        assert_eq!(std::str::from_utf8(result.msg_id.unwrap()).unwrap(), "ID47");
        assert_eq!(
            std::str::from_utf8(result.message.unwrap()).unwrap(),
            "'su root' failed for lonvick on /dev/pts/8"
        );
    }

    // Edge case tests to ensure no panic occurs
    #[test]
    fn test_empty_input() {
        let input = b"";
        let result = parse(input);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), ParseError::EmptyInput);
    }

    #[test]
    fn test_malformed_structured_data_unclosed() {
        let input = b"<34>1 - - - - - [id@123 key=\"value\" ";
        let msg = expect_rfc5424(input);
        assert_eq!(msg.priority.facility, 4);
        assert_eq!(msg.priority.severity, 2);
        assert_eq!(msg.version, 1);
        assert_eq!(msg.timestamp, None);
        assert_eq!(msg.hostname, None);
        assert_eq!(msg.app_name, None);
        assert_eq!(msg.proc_id, None);
        assert_eq!(msg.msg_id, None);
        // Unclosed structured data should be captured as is
        assert_eq!(
            msg.structured_data,
            Some(b"[id@123 key=\"value\" ".as_slice())
        );
        assert_eq!(msg.message, None);
    }

    #[test]
    fn test_structured_data_with_escaped_bracket() {
        let input = b"<34>1 - - - - - [id@123 key=\"val\\]ue\"] Message";
        let msg = expect_rfc5424(input);
        assert_eq!(msg.priority.facility, 4);
        assert_eq!(msg.priority.severity, 2);
        assert_eq!(msg.version, 1);
        assert_eq!(msg.timestamp, None);
        assert_eq!(msg.hostname, None);
        assert_eq!(msg.app_name, None);
        assert_eq!(msg.proc_id, None);
        assert_eq!(msg.msg_id, None);
        // Parser correctly handles escaped bracket within quotes
        assert_eq!(
            msg.structured_data,
            Some(b"[id@123 key=\"val\\]ue\"]".as_slice())
        );
        assert_eq!(msg.message, Some(b"Message".as_slice()));
    }

    #[test]
    fn test_single_bracket() {
        let input = b"<34>1 - - - - - [ Message";
        let msg = expect_rfc5424(input);
        assert_eq!(msg.priority.facility, 4);
        assert_eq!(msg.priority.severity, 2);
        assert_eq!(msg.version, 1);
        assert_eq!(msg.timestamp, None);
        assert_eq!(msg.hostname, None);
        assert_eq!(msg.app_name, None);
        assert_eq!(msg.proc_id, None);
        assert_eq!(msg.msg_id, None);
        // Unclosed bracket - everything after '[' is treated as structured data
        assert_eq!(msg.structured_data, Some(b"[ Message".as_slice()));
        assert_eq!(msg.message, None);
    }

    #[test]
    fn test_version_followed_by_eof() {
        let input = b"<34>1 ";
        let msg = expect_rfc5424(input);
        assert_eq!(msg.priority.facility, 4);
        assert_eq!(msg.priority.severity, 2);
        assert_eq!(msg.version, 1);
        // All fields should be None when missing
        assert_eq!(msg.timestamp, None);
        assert_eq!(msg.hostname, None);
        assert_eq!(msg.app_name, None);
        assert_eq!(msg.proc_id, None);
        assert_eq!(msg.msg_id, None);
        assert_eq!(msg.structured_data, None);
        assert_eq!(msg.message, None);
    }

    #[test]
    fn test_incomplete_fields() {
        let input = b"<34>1 2003";
        let msg = expect_rfc5424(input);
        assert_eq!(msg.priority.facility, 4);
        assert_eq!(msg.priority.severity, 2);
        assert_eq!(msg.version, 1);
        // "2003" is treated as timestamp (even if incomplete)
        assert_eq!(msg.timestamp, Some(b"2003".as_slice()));
        // Rest of fields are missing
        assert_eq!(msg.hostname, None);
        assert_eq!(msg.app_name, None);
        assert_eq!(msg.proc_id, None);
        assert_eq!(msg.msg_id, None);
        assert_eq!(msg.structured_data, None);
        assert_eq!(msg.message, None);
    }

    #[test]
    fn test_structured_data_edge_cases() {
        // Test with empty structured data '[]'
        let input = b"<34>1 - - - - - [] Message";
        let msg = expect_rfc5424(input);
        assert_eq!(msg.priority.facility, 4);
        assert_eq!(msg.priority.severity, 2);
        assert_eq!(msg.version, 1);
        assert_eq!(msg.timestamp, None);
        assert_eq!(msg.hostname, None);
        assert_eq!(msg.app_name, None);
        assert_eq!(msg.proc_id, None);
        assert_eq!(msg.msg_id, None);
        assert_eq!(msg.structured_data, Some(b"[]".as_slice()));
        assert_eq!(msg.message, Some(b"Message".as_slice()));

        // Test with nested brackets (invalid but shouldn't panic)
        let input2 = b"<34>1 - - - - - [id@123 [nested] key=\"value\"] Message";
        let msg2 = expect_rfc5424(input2);
        assert_eq!(msg2.priority.facility, 4);
        assert_eq!(msg2.priority.severity, 2);
        assert_eq!(msg2.version, 1);
        assert_eq!(msg2.timestamp, None);
        assert_eq!(msg2.hostname, None);
        assert_eq!(msg2.app_name, None);
        assert_eq!(msg2.proc_id, None);
        assert_eq!(msg2.msg_id, None);
        // Parser treats nested brackets as part of the structured data
        assert_eq!(
            msg2.structured_data,
            Some(b"[id@123 [nested] key=\"value\"]".as_slice())
        );
        assert_eq!(msg2.message, Some(b"Message".as_slice()));
    }

    #[test]
    fn test_extreme_whitespace() {
        let input = b"<34>1                             -     -    -   -   -    Message";
        let msg = expect_rfc5424(input);
        assert_eq!(msg.priority.facility, 4);
        assert_eq!(msg.priority.severity, 2);
        assert_eq!(msg.version, 1);
        // When parse_field encounters leading spaces, it finds the first space at position 0
        // This creates an empty field, which becomes None
        assert_eq!(msg.timestamp, None);
        assert_eq!(msg.hostname, None);
        assert_eq!(msg.app_name, None);
        assert_eq!(msg.proc_id, None);
        assert_eq!(msg.msg_id, None);
        assert_eq!(msg.structured_data, None);
        // The parser consumes one space for each field parsed (5 fields before structured data)
        // So the message starts with fewer spaces than the original
        assert_eq!(
            msg.message,
            Some(b"                       -     -    -   -   -    Message".as_slice())
        );
    }

    /// Scenario: A malformed element has a bracket in a name or text directly after an apparent closing bracket.
    /// Guarantees: The parser keeps the whole malformed element and returns the message separately.
    #[test]
    fn malformed_sd_id_prefix_preserves_nested_brackets() {
        for element in [
            format!("[a[{}] tail]", "b".repeat(31)),
            format!(r#"[id {}[="v"] tail]"#, "p".repeat(32)),
            "[a[b=c] tail]".into(),
            "[a[b]c]".into(),
            "[a[b broken] tail]".into(),
            r#"[a[b k="unescaped]"] tail]"#.into(),
            r#"[id [key="v"]c][next[id]"#.into(),
        ] {
            let wire = format!("{element} hello");
            assert_eq!(
                parse_structured_data(wire.as_bytes()),
                (Some(element.as_bytes()), Some(b"hello".as_slice()))
            );
        }
        assert_eq!(
            parse_structured_data(b"[a[b] tail] hello"),
            (Some(b"[a[b]".as_slice()), Some(b"tail] hello".as_slice()))
        );
        assert_eq!(
            parse_structured_data(br#"[a[b k="bad\q"] tail] hello"#),
            (
                Some(br#"[a[b k="bad\q"]"#.as_slice()),
                Some(b"tail] hello".as_slice())
            )
        );
    }
}
