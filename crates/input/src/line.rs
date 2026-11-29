//! The line format: what the front end writes, one line at a time.
//!
//! ```text
//! priors 0.172 0.369 0.304 0.156
//! frame 0.0712 0.8013 0.0921 0.0354
//! missed
//! ```
//!
//! The first line is the decoder's priors, once. Every line after it is one
//! bin: `frame` and the four class probabilities, in the decoder's class
//! order, or `missed` for a bin with no frame. Words are separated by spaces
//! or tabs, and spaces at either end and a CR before the newline are ignored.
//! Numbers are decimal, as Rust's `f64` parser reads them (`0.5`, `5e-1`).

use std::fmt;
use std::io::{self, BufRead};

use governor_intent::{Bin, CLASSES, Priors};

/// The longest line taken, without its newline. A frame line with four
/// probabilities written out in full is about 110 bytes.
pub const MAX_LINE: usize = 1024;

/// Why a line isn't what it should be.
#[derive(Clone, Debug, PartialEq)]
pub enum Bad {
    /// It doesn't start with a word the format knows, or it's empty.
    Word(String),
    /// It has the wrong number of words after its first.
    Count { word: &'static str, count: usize },
    /// One of its numbers isn't a number.
    Number(String),
    /// The priors aren't usable: one is 0 or below, or not finite.
    Priors(governor_intent::Invalid),
    /// It runs past `MAX_LINE` bytes.
    TooLong,
}

impl fmt::Display for Bad {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Word(word) if word.is_empty() => f.write_str("an empty line"),
            Self::Word(word) => write!(f, "{word:?} isn't priors, frame or missed"),
            Self::Count { word, count } => {
                write!(f, "{word} takes {CLASSES} numbers, not {count}")
            }
            Self::Number(word) => write!(f, "{word:?} isn't a number"),
            Self::Priors(invalid) => write!(f, "{invalid}"),
            Self::TooLong => write!(f, "a line over {MAX_LINE} bytes"),
        }
    }
}

/// The priors line.
pub fn priors(line: &str) -> Result<Priors, Bad> {
    let numbers = numbers(line, "priors")?;
    Priors::new(numbers).map_err(Bad::Priors)
}

/// A bin's line.
pub fn bin(line: &str) -> Result<Bin, Bad> {
    if line.split_ascii_whitespace().eq(["missed"]) {
        return Ok(Bin::Missed);
    }
    numbers(line, "frame").map(Bin::Frame)
}

/// The four numbers after `word`.
fn numbers(line: &str, word: &'static str) -> Result<[f64; CLASSES], Bad> {
    let mut words = line.split_ascii_whitespace();
    let first = words.next().unwrap_or("");
    if first != word {
        return Err(Bad::Word(first.to_owned()));
    }
    let rest: Vec<&str> = words.collect();
    if rest.len() != CLASSES {
        return Err(Bad::Count {
            word,
            count: rest.len(),
        });
    }
    let mut numbers = [0.0; CLASSES];
    for (number, text) in numbers.iter_mut().zip(rest) {
        *number = text.parse().map_err(|_| Bad::Number(text.to_owned()))?;
    }
    Ok(numbers)
}

/// One line read from the input.
#[derive(Debug, PartialEq)]
pub enum Read {
    /// The line, without its newline. Bytes that aren't UTF-8 are replaced,
    /// so such a line is just a bad one.
    Line(String),
    /// A line over `MAX_LINE` bytes, read through to its newline and dropped.
    TooLong,
}

/// The next line, or `None` at the end of the input. A last line without a
/// newline counts too. However long a line runs, no more than `MAX_LINE`
/// bytes of it are kept.
pub fn next<R: BufRead>(input: &mut R) -> io::Result<Option<Read>> {
    let mut line = Vec::new();
    let mut too_long = false;
    let mut any = false;
    loop {
        let buffer = match input.fill_buf() {
            Ok(buffer) => buffer,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buffer.is_empty() {
            break;
        }
        any = true;
        let newline = buffer.iter().position(|&byte| byte == b'\n');
        let chunk = &buffer[..newline.unwrap_or(buffer.len())];
        if !too_long {
            if line.len() + chunk.len() > MAX_LINE {
                too_long = true;
                line = Vec::new();
            } else {
                line.extend_from_slice(chunk);
            }
        }
        let used = chunk.len() + usize::from(newline.is_some());
        input.consume(used);
        if newline.is_some() {
            break;
        }
    }
    if !any {
        return Ok(None);
    }
    if too_long {
        return Ok(Some(Read::TooLong));
    }
    Ok(Some(Read::Line(
        String::from_utf8_lossy(&line).into_owned(),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_line_is_four_probabilities_in_class_order() {
        assert_eq!(
            bin("frame 0.1 0.7 0.15 0.05"),
            Ok(Bin::Frame([0.1, 0.7, 0.15, 0.05]))
        );
        assert_eq!(
            bin("  frame\t1e-1 7E-1 .15 +0.05 \r"),
            Ok(Bin::Frame([0.1, 0.7, 0.15, 0.05])),
            "tabs, exponents, padding and a CR"
        );
    }

    #[test]
    fn a_missed_line_is_a_bin_with_no_frame() {
        assert_eq!(bin("missed"), Ok(Bin::Missed));
        assert_eq!(bin(" missed \r"), Ok(Bin::Missed));
        assert_eq!(bin("missed 0.25"), Err(Bad::Word("missed".into())));
        assert_eq!(bin("MISSED"), Err(Bad::Word("MISSED".into())));
    }

    #[test]
    fn numbers_the_filter_refuses_still_parse_as_a_frame() {
        // The filter turns these into missed bins; the parser only reads.
        let Ok(Bin::Frame(p)) = bin("frame NaN inf -0.5 2") else {
            panic!("not a frame");
        };
        assert!(p[0].is_nan());
        assert_eq!(&p[1..], [f64::INFINITY, -0.5, 2.0]);
    }

    #[test]
    fn bad_bin_lines_are_refused_with_the_reason() {
        assert_eq!(bin(""), Err(Bad::Word(String::new())));
        assert_eq!(bin("   \r"), Err(Bad::Word(String::new())));
        assert_eq!(
            bin("0.1 0.7 0.1 0.1"),
            Err(Bad::Word("0.1".into())),
            "no word"
        );
        assert_eq!(
            bin("frame 0.1 0.7 0.2"),
            Err(Bad::Count {
                word: "frame",
                count: 3
            })
        );
        assert_eq!(
            bin("frame 0.1 0.7 0.1 0.1 0.0"),
            Err(Bad::Count {
                word: "frame",
                count: 5
            })
        );
        assert_eq!(bin("frame 0.1 0,7 0.1 0.1"), Err(Bad::Number("0,7".into())));
        assert_eq!(
            bin("priors 0.25 0.25 0.25 0.25"),
            Err(Bad::Word("priors".into())),
            "priors come once, first"
        );
    }

    #[test]
    fn the_priors_line_gives_four_priors_above_0() {
        assert_eq!(
            priors("priors 0.172 0.369 0.304 0.156").map(|p| p.get()),
            Ok([0.172, 0.369, 0.304, 0.156])
        );
        assert_eq!(
            priors("priors 0.1 0 0.4 0.5"),
            Err(Bad::Priors(governor_intent::Invalid::Prior { class: 1 }))
        );
        assert_eq!(
            priors("frame 0.25 0.25 0.25 0.25"),
            Err(Bad::Word("frame".into()))
        );
        assert_eq!(
            priors("priors 0.25 0.25"),
            Err(Bad::Count {
                word: "priors",
                count: 2
            })
        );
    }

    #[test]
    fn refusals_say_why() {
        assert_eq!(Bad::Word(String::new()).to_string(), "an empty line");
        assert_eq!(
            Bad::Word("fram".into()).to_string(),
            "\"fram\" isn't priors, frame or missed"
        );
        assert_eq!(
            Bad::Count {
                word: "frame",
                count: 3
            }
            .to_string(),
            "frame takes 4 numbers, not 3"
        );
        assert_eq!(
            Bad::TooLong.to_string(),
            format!("a line over {MAX_LINE} bytes")
        );
    }

    fn lines(input: &[u8]) -> Vec<Read> {
        // A tiny buffer, so lines cross many reads.
        let mut input = io::BufReader::with_capacity(7, input);
        std::iter::from_fn(|| next(&mut input).unwrap()).collect()
    }

    fn line(text: &str) -> Read {
        Read::Line(text.to_owned())
    }

    #[test]
    fn lines_are_read_one_at_a_time_and_a_last_one_needs_no_newline() {
        assert_eq!(
            lines(b"priors 1 1 1 1\nmissed\r\n\nframe 1 0 0 0"),
            [
                line("priors 1 1 1 1"),
                line("missed\r"),
                line(""),
                line("frame 1 0 0 0")
            ]
        );
        assert_eq!(lines(b""), []);
        assert_eq!(lines(b"\n"), [line("")]);
    }

    #[test]
    fn a_line_over_the_limit_is_dropped_and_the_next_one_read() {
        let mut input = vec![b'x'; MAX_LINE + 1];
        input.extend_from_slice(b"\nmissed\n");
        assert_eq!(lines(&input), [Read::TooLong, line("missed")]);
        // Exactly at the limit is still a line.
        let mut input = vec![b'x'; MAX_LINE];
        input.push(b'\n');
        assert_eq!(lines(&input), [line(&"x".repeat(MAX_LINE))]);
        // A last line over the limit, without a newline.
        assert_eq!(lines(&vec![b'x'; MAX_LINE * 3]), [Read::TooLong]);
    }

    #[test]
    fn bytes_that_arent_utf8_make_a_bad_line_not_an_error() {
        let read = lines(b"frame \xff 0 0 0\nmissed\n");
        assert_eq!(read[1], line("missed"));
        let Read::Line(text) = &read[0] else {
            panic!("not a line")
        };
        assert!(matches!(bin(text), Err(Bad::Number(_))));
    }
}
