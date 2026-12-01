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

pub(crate) fn parse_structured_data(remaining: &[u8]) -> (Option<&[u8]>, Option<&[u8]>) {
    if remaining.is_empty() {
        (None, None)
    } else if remaining.starts_with(b"-") {
        let msg_start = remaining
            .iter()
            .position(|&b| b == b' ')
            .map(|i| i + 1)
            .unwrap_or(remaining.len());
        let message = if msg_start < remaining.len() {
            Some(&remaining[msg_start..])
        } else {
            None
        };
        (None, message)
    } else if remaining.starts_with(b"[") {
        // Find end of all consecutive structured data elements
        let mut bracket_count = 0;
        let mut end_pos = 0;
        let mut i = 0;
        let mut in_quotes = false;
        let mut escaped = false;
        let mut element_start = None;

        while i < remaining.len() {
            let byte = remaining[i];

            if escaped {
                escaped = false;
                // Skip this character - it's escaped
                i += 1;
                continue;
            } else if byte == b'\\' && in_quotes {
                // Only treat backslash as escape character inside quotes
                escaped = true;
            } else if byte == b'"' {
                in_quotes = !in_quotes;
            } else if !in_quotes {
                if byte == b'[' {
                    // An extra '[' may be part of a name. Check once per element;
                    // if the check fails, keep counting brackets without trying again.
                    if bracket_count == 0 {
                        element_start = Some(i);
                    } else if let Some(start) = element_start.take()
                        && let Some(len) = rfc_elements_len(&remaining[start..])
                    {
                        i = start + len - 1;
                        continue;
                    }
                    bracket_count += 1;
                } else if byte == b']' {
                    bracket_count -= 1;
                    if bracket_count == 0 {
                        // Found end of current SD-ELEMENT, check if there's another one
                        let mut j = i + 1;

                        // Skip any whitespace
                        while j < remaining.len() && remaining[j] == b' ' {
                            j += 1;
                        }

                        // If next non-space character is '[', continue parsing more SD-ELEMENTs
                        if j < remaining.len() && remaining[j] == b'[' {
                            i = j - 1; // Will be incremented at end of loop
                        } else {
                            // No more SD-ELEMENTs, this is the end
                            end_pos = i + 1;
                            break;
                        }
                    }
                }
            }
            i += 1;
        }

        // If we didn't find a closing bracket, treat the rest as structured data
        if end_pos == 0 && bracket_count > 0 {
            // Unclosed structured data - take everything
            (Some(remaining), None)
        } else if end_pos > 0 {
            let sd = &remaining[..end_pos];
            let msg_start = if end_pos < remaining.len() && remaining[end_pos] == b' ' {
                end_pos + 1
            } else {
                end_pos
            };
            let message = if msg_start < remaining.len() {
                Some(&remaining[msg_start..])
            } else {
                None
            };
            (Some(sd), message)
        } else {
            (None, Some(remaining))
        }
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
        // This represents Example 4 from RFC 5424 Section 6.5
        let mut input = b"<165>1 2003-08-24T05:14:15.000003-07:00 192.0.2.1 myproc 8710 - [exampleSDID@32473 iut=\"3\" eventSource=\"Application\" eventID=\"1011\"] ".to_vec();
        input.extend_from_slice(&[0xEF, 0xBB, 0xBF]); // UTF-8 BOM
        input.extend_from_slice(b"An application event log entry");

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
            Some(b"An application event log entry".as_slice())
        );
    }

    #[test]
    fn test_rfc5424_minimal_message() {
        // Minimal valid RFC 5424 message
        let input = b"<34>1 - - - - - - ";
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
        // Captures all structured data elements including spaces
        assert_eq!(
            result.structured_data,
            Some(
                b"[id1@123 key1=\"val1\"] [id2@456 key2=\"val2\"] [id3@789 key3=\"val3\"]"
                    .as_slice()
            )
        );
        assert_eq!(result.message, Some(b"Message text".as_slice()));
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
