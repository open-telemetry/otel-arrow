# RFC 5424 parser examples

These are inputs and outputs from the [parser tests](parser/rfc5424.rs).
`None` means there is no value for that field. `\xEF\xBB\xBF` stands for the
three bytes of the UTF-8 byte order mark (written `\u{feff}` in Rust strings).
The parser can accept input
that the RFC marks as invalid. See [parsing behavior](syslog-parsing-behavior.md).

## Structured data

[Section 6.3.5](https://www.rfc-editor.org/rfc/rfc5424#section-6.3.5) shows
only the structured data. The tests add a header. In example 5, the RFC uses
`...` to leave out details. The test uses `sample` for the signature.

| Test input | Structured data returned | Message returned | Structured data valid per RFC? | RFC section |
| --- | --- | --- | --- | --- |
| `<34>1 - - - - - [exampleSDID@32473 iut="3" eventSource="Application" eventID="1011"]` | `[exampleSDID@32473 iut="3" eventSource="Application" eventID="1011"]` | `None` | Yes | 6.3.5 #1 |
| `<34>1 - - - - - [exampleSDID@32473 iut="3" eventSource="Application" eventID="1011"][examplePriority@32473 class="high"]` | `[exampleSDID@32473 iut="3" eventSource="Application" eventID="1011"][examplePriority@32473 class="high"]` | `None` | Yes | 6.3.5 #2 |
| `<34>1 - - - - - [exampleSDID@32473 iut="3" eventSource="Application" eventID="1011"] [examplePriority@32473 class="high"]` | `[exampleSDID@32473 iut="3" eventSource="Application" eventID="1011"]` | `[examplePriority@32473 class="high"]` | Invalid as two elements. The space starts the message. | 6.3.5 #3 |
| `<34>1 - - - - - [ exampleSDID@32473 iut="3" eventSource="Application" eventID="1011"][examplePriority@32473 class="high"]` | `[ exampleSDID@32473 iut="3" eventSource="Application" eventID="1011"][examplePriority@32473 class="high"]` | `None` | Invalid. The ID must immediately follow `[`. | 6.3.5 #4 |
| `<34>1 - - - - - [sigSig ver="1" rsID="1234" signature="sample"]` | `[sigSig ver="1" rsID="1234" signature="sample"]` | `None` | Yes, for the input shown | 6.3.5 #5 |

In example 4, the parser returns both bracketed parts as structured data,
including the space before `exampleSDID@32473`. It does not fix or drop the field.

## Complete messages

[Section 6.5](https://www.rfc-editor.org/rfc/rfc5424#section-6.5) shows the
whole message. In example 3, the three dots at the end are part of the message.

| Test input | Structured data returned | Message returned | Whole message valid per RFC? | RFC section |
| --- | --- | --- | --- | --- |
| `<34>1 2003-10-11T22:14:15.003Z mymachine.example.com su - ID47 - \xEF\xBB\xBF'su root' failed for lonvick on /dev/pts/8` | `None` | `'su root' failed for lonvick on /dev/pts/8` | Yes | 6.5 #1 |
| `<165>1 2003-08-24T05:14:15.000003-07:00 192.0.2.1 myproc 8710 - - %% It's time to make the do-nuts.` | `None` | `%% It's time to make the do-nuts.` | Yes | 6.5 #2 |
| `<165>1 2003-10-11T22:14:15.003Z mymachine.example.com evntslog - ID47 [exampleSDID@32473 iut="3" eventSource="Application" eventID="1011"] \xEF\xBB\xBFAn application event log entry...` | `[exampleSDID@32473 iut="3" eventSource="Application" eventID="1011"]` | `An application event log entry...` | Yes | 6.5 #3 |
| `<165>1 2003-10-11T22:14:15.003Z mymachine.example.com evntslog - ID47 [exampleSDID@32473 iut="3" eventSource="Application" eventID="1011"][examplePriority@32473 class="high"]` | `[exampleSDID@32473 iut="3" eventSource="Application" eventID="1011"][examplePriority@32473 class="high"]` | `None` | Yes | 6.5 #4 |

## Timestamps

[Section 6.2.3.1](https://www.rfc-editor.org/rfc/rfc5424#section-6.2.3.1)
shows just the timestamps. The parser returns each timestamp as written,
without checking how many digits follow the decimal point.

| Test input | Structured data returned | Message returned | Timestamp returned | Timestamp valid per RFC? | RFC section |
| --- | --- | --- | --- | --- | --- |
| `<0>1 1985-04-12T23:20:50.52Z - - - - -` | `None` | `None` | `1985-04-12T23:20:50.52Z` | Yes | 6.2.3.1 #1 |
| `<0>1 1985-04-12T19:20:50.52-04:00 - - - - -` | `None` | `None` | `1985-04-12T19:20:50.52-04:00` | Yes | 6.2.3.1 #2 |
| `<0>1 2003-10-11T22:14:15.003Z - - - - -` | `None` | `None` | `2003-10-11T22:14:15.003Z` | Yes | 6.2.3.1 #3 |
| `<0>1 2003-08-24T05:14:15.000003-07:00 - - - - -` | `None` | `None` | `2003-08-24T05:14:15.000003-07:00` | Yes | 6.2.3.1 #4 |
| `<0>1 2003-08-24T05:14:15.000000003-07:00 - - - - -` | `None` | `None` | `2003-08-24T05:14:15.000000003-07:00` | Invalid. There are nine digits after the decimal point; the RFC allows at most six. | 6.2.3.1 #5 |

## Registered elements

[Section 7.1.4](https://www.rfc-editor.org/rfc/rfc5424#section-7.1.4) and
[section 7.2.5](https://www.rfc-editor.org/rfc/rfc5424#section-7.2.5) give
structured-data fields. The tests add a header and the message `text`.

| Test input | Structured data returned | Message returned | Structured data valid per RFC? | RFC section |
| --- | --- | --- | --- | --- |
| `<165>1 - - - - - [timeQuality tzKnown="0" isSynced="0"] text` | `[timeQuality tzKnown="0" isSynced="0"]` | `text` | Yes | 7.1.4 |
| `<165>1 - - - - - [timeQuality tzKnown="1" isSynced="1"] text` | `[timeQuality tzKnown="1" isSynced="1"]` | `text` | Yes | 7.1.4 |
| `<165>1 - - - - - [timeQuality tzKnown="1" isSynced="1" syncAccuracy="60000000"] text` | `[timeQuality tzKnown="1" isSynced="1" syncAccuracy="60000000"]` | `text` | Yes | 7.1.4 |
| `<165>1 - - - - - [origin ip="192.0.2.1" ip="192.0.2.129"] text` | `[origin ip="192.0.2.1" ip="192.0.2.129"]` | `text` | Yes | 7.2.5 |
