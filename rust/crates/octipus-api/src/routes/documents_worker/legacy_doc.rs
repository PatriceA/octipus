//! Legacy Word `.doc` (OLE2, Word 97–2003): body, footnotes and endnotes, as
//! `word-extractor` 1.0 reads them for `extractDocLegacy`
//! (src/core/documents/processor.ts:844): the piece table (`writePieces`),
//! deleted revisions blanked (`writeCharacterProperties`), table-row marks
//! (`writeParagraphProperties`), then `clean` and `filter` per part.
//!
//! Deviations, both where the library writes the text `undefined` into the
//! document (a JS `replace` callback without a table entry): a soft hyphen
//! (0x1F) is dropped, and an 8-bit byte 0x80–0x9F without a cp1252 mapping
//! stays as that code point.

use std::io::{Cursor, Read};

/// One text piece (`writePieces`), its text in UTF-16 units like a JS string.
struct Piece {
    start_cp: i64,
    end_cp: i64,
    start_file_pos: i64,
    size: i64,
    bpc: i64,
    text: Vec<u16>,
}

const OUT_OF_RANGE: &str = "The value of \"offset\" is out of range.";

fn u8_at(b: &[u8], at: i64) -> Result<u8, String> {
    usize::try_from(at)
        .ok()
        .and_then(|i| b.get(i).copied())
        .ok_or_else(|| OUT_OF_RANGE.to_owned())
}

fn u16_at(b: &[u8], at: i64) -> Result<i64, String> {
    Ok(i64::from(u8_at(b, at)?) | i64::from(u8_at(b, at + 1)?) << 8)
}

fn u32_at(b: &[u8], at: i64) -> Result<i64, String> {
    Ok(u16_at(b, at)? | u16_at(b, at + 2)? << 16)
}

/// `Buffer.slice(start, end)`: clamped, never fails.
fn slice(b: &[u8], start: i64, end: i64) -> &[u8] {
    let len = i64::try_from(b.len()).unwrap_or(i64::MAX);
    let clamp = |v: i64| usize::try_from(v.clamp(0, len)).unwrap_or(0);
    let (s, e) = (clamp(start), clamp(end));
    if s >= e { &[] } else { &b[s..e] }
}

/// `binaryToUnicode`: cp1252's 0x80–0x9F.
fn cp1252(b: u8) -> u16 {
    const HIGH: [u16; 32] = [
        0x80, 0x81, 0x201a, 0x0192, 0x201e, 0x2026, 0x2020, 0x2021, 0x02c6, 0x2030, 0x0160, 0x2039,
        0x0152, 0x8d, 0x017d, 0x8f, 0x90, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014,
        0x02dc, 0x2122, 0x0161, 0x203a, 0x0153, 0x9d, 0x017e, 0x0178,
    ];
    if (0x80..0xa0).contains(&b) {
        HIGH[usize::from(b - 0x80)]
    } else {
        u16::from(b)
    }
}

fn read_stream(doc: &mut cfb::CompoundFile<Cursor<&[u8]>>, name: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    doc.open_stream(name)
        .map_err(|e| e.to_string())?
        .read_to_end(&mut out)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

/// `writePieces`: the `Clx` at `fcClx` (0x01A2) in the table stream.
fn pieces(word: &[u8], table: &[u8]) -> Result<Vec<Piece>, String> {
    let mut pos = u32_at(word, 0x01a2)?;
    while u8_at(table, pos)? == 1 {
        pos += 1;
        pos += 2 + u16_at(table, pos)?;
    }
    if u8_at(table, pos)? != 2 {
        return Err("Internal error: ccorrupted Word file".into());
    }
    pos += 1;
    let size = u32_at(table, pos)?;
    pos += 4;
    if (size - 4) % 12 != 0 {
        return Err(OUT_OF_RANGE.into());
    }
    let count = (size - 4) / 12;
    let (mut start_cp, mut out) = (0, Vec::new());
    for x in 0..count.max(0) {
        let mut fc = u32_at(table, pos + (count + 1) * 4 + x * 8 + 2)?;
        let unicode = fc & 0x4000_0000 == 0;
        if !unicode {
            fc = (fc & !0x4000_0000) / 2;
        }
        let bpc = if unicode { 2 } else { 1 };
        let chars = u32_at(table, pos + (x + 1) * 4)? - u32_at(table, pos + x * 4)?;
        let size = bpc * chars;
        let bytes = slice(word, fc, fc + size);
        let text: Vec<u16> = if unicode {
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .collect()
        } else {
            bytes.iter().map(|b| cp1252(*b)).collect()
        };
        let end_cp = start_cp + i64::try_from(text.len()).unwrap_or(i64::MAX);
        out.push(Piece {
            start_cp,
            end_cp,
            start_file_pos: fc,
            size,
            bpc,
            text,
        });
        start_cp = end_cp;
    }
    Ok(out)
}

/// `Array.prototype.slice` bounds on a UTF-16 text.
fn js_slice(t: &[u16], start: i64, end: Option<i64>) -> Vec<u16> {
    let len = i64::try_from(t.len()).unwrap_or(i64::MAX);
    let rel = |v: i64| if v < 0 { (len + v).max(0) } else { v.min(len) };
    let (s, e) = (rel(start), end.map_or(len, rel));
    if s >= e {
        vec![]
    } else {
        t[usize::try_from(s).unwrap_or(0)..usize::try_from(e).unwrap_or(0)].to_vec()
    }
}

/// `replaceSelectedRangeByFilePos` / `fillPieceRangeByFilePos`.
fn fill_by_file_pos(pieces: &mut [Piece], start: i64, end: i64, ch: u16) {
    let index = |p: i64, ps: &[Piece]| ps.iter().position(|x| p <= x.start_file_pos + x.size);
    let (Some(first), Some(last)) = (index(start, pieces), index(end, pieces)) else {
        return;
    };
    for piece in pieces.iter_mut().take(last + 1).skip(first) {
        let (ps, pe) = (piece.start_file_pos, piece.start_file_pos + piece.size);
        let (s, e) = (start.max(ps), end.min(pe));
        let mut text = if s == ps {
            vec![]
        } else {
            js_slice(&piece.text, 0, Some((s - ps) / piece.bpc))
        };
        let pad = if e > s { (e - s) / piece.bpc } else { 0 };
        text.extend(std::iter::repeat_n(ch, usize::try_from(pad).unwrap_or(0)));
        if e != pe {
            text.extend(js_slice(&piece.text, (e - pe) / piece.bpc, None));
        }
        piece.text = text;
    }
}

/// `processSprms`: each `(offset, sprm, ispmd)` of a grpprl from `offset`.
fn sprms(b: &[u8], mut offset: i64, mut each: impl FnMut(i64, i64, i64)) -> Result<(), String> {
    let len = i64::try_from(b.len()).unwrap_or(i64::MAX);
    while offset < len - 1 {
        let sprm = u16_at(b, offset)?;
        offset += 2;
        each(offset, sprm, sprm & 0x1f);
        offset += match (sprm >> 13) & 0x07 {
            0 | 1 => 1,
            2 | 4 | 5 => 2,
            3 => 4,
            6 => i64::from(u8_at(b, offset)?) + 1,
            _ => 3,
        };
    }
    Ok(())
}

/// The `(count, data offset)` of a `PlcBte` of `lcb` bytes.
fn plc_count(lcb: i64) -> Result<i64, String> {
    if lcb > 4 && (lcb - 4) % 8 != 0 {
        return Err(OUT_OF_RANGE.into());
    }
    Ok(((lcb - 4) / 8).max(0))
}

/// `writeCharacterProperties`: deleted revisions become NULs.
fn mark_deletions(word: &[u8], table: &[u8], pieces: &mut [Piece]) -> Result<(), String> {
    let (fc, lcb) = (u32_at(word, 0x00fa)?, u32_at(word, 0x00fe)?);
    let count = plc_count(lcb)?;
    let plc = slice(table, fc, fc + lcb);
    let mut last_end: Option<i64> = None;
    for i in 0..count {
        let block = u32_at(plc, (count + 1) * 4 + i * 4)?;
        let fkp = slice(word, block * 512, (block + 1) * 512);
        let crun = i64::from(u8_at(fkp, 511)?);
        for j in 0..crun {
            let (rgfc, next) = (u32_at(fkp, j * 4)?, u32_at(fkp, (j + 1) * 4)?);
            let rgb = i64::from(u8_at(fkp, (crun + 1) * 4 + j)?);
            if rgb == 0 {
                continue;
            }
            let cb = i64::from(u8_at(fkp, rgb * 2)?);
            let grpprl = slice(fkp, rgb * 2 + 1, rgb * 2 + 1 + cb);
            let mut deleted = false;
            sprms(grpprl, 0, |offset, _, ispmd| {
                // `ispmd === sprmCFRMarkDel` (0x00), as the library compares.
                deleted |= ispmd == 0 && u8_at(grpprl, offset).is_ok_and(|v| v & 1 == 1);
            })?;
            if deleted {
                let from = if last_end == Some(rgfc) {
                    last_end.unwrap_or(rgfc)
                } else {
                    rgfc
                };
                fill_by_file_pos(pieces, from, next, 0);
                last_end = Some(next);
            }
        }
    }
    Ok(())
}

/// `writeParagraphProperties`: a paragraph with sprm 0x2417 becomes newlines.
fn mark_rows(word: &[u8], table: &[u8], pieces: &mut [Piece]) -> Result<(), String> {
    let (fc, lcb) = (u32_at(word, 0x0102)?, u32_at(word, 0x0106)?);
    let count = plc_count(lcb)?;
    let plc = slice(table, fc, fc + lcb);
    for i in 0..count {
        let block = u32_at(plc, (count + 1) * 4 + i * 4)?;
        let fkp = slice(word, block * 512, (block + 1) * 512);
        let crun = i64::from(u8_at(fkp, 511)?);
        for j in 0..crun {
            let (rgfc, next) = (u32_at(fkp, j * 4)?, u32_at(fkp, (j + 1) * 4)?);
            let at = i64::from(u8_at(fkp, (crun + 1) * 4 + j * 13)?) * 2;
            let cb = i64::from(u8_at(fkp, at)?);
            let grp = if cb == 0 {
                let cb2 = i64::from(u8_at(fkp, at + 1)?);
                slice(fkp, at + 2, at + 2 + 2 * cb2)
            } else {
                slice(fkp, at + 1, at + 2 * cb)
            };
            u16_at(grp, 0)?; // `istd`: a short group throws in the library too.
            let mut row = false;
            sprms(grp, 2, |_, sprm, _| row |= sprm == 0x2417)?;
            if row {
                fill_by_file_pos(pieces, rgfc, next, u16::from(b'\n'));
            }
        }
    }
    Ok(())
}

/// `getTextRangeByCP`, with `substring`'s clamping and swapping.
fn range(pieces: &[Piece], start: i64, end: i64) -> Vec<u16> {
    let index = |p: i64| pieces.iter().position(|x| p <= x.end_cp);
    let (Some(first), Some(last)) = (index(start), index(end)) else {
        return vec![];
    };
    let mut out = Vec::new();
    for (i, piece) in pieces.iter().enumerate().take(last + 1).skip(first) {
        let len = i64::try_from(piece.text.len()).unwrap_or(i64::MAX);
        let a = if i == first {
            start - piece.start_cp
        } else {
            0
        };
        let b = if i == last {
            end - piece.start_cp
        } else {
            piece.end_cp
        };
        let (a, b) = (a.clamp(0, len), b.clamp(0, len));
        let (a, b) = (a.min(b), a.max(b));
        out.extend_from_slice(
            &piece.text[usize::try_from(a).unwrap_or(0)..usize::try_from(b).unwrap_or(0)],
        );
    }
    out
}

/// `clean`: control marks to text, fields to their results, the rest of
/// 0x00–0x07 dropped.
fn clean(text: &[u16]) -> Vec<u16> {
    let mut s: Vec<u16> = text
        .iter()
        .filter_map(|&c| match c {
            0x02 | 0x05 | 0x08 => Some(0),
            0x07 => Some(u16::from(b'\t')),
            0x0a..=0x0d => Some(u16::from(b'\n')),
            0x1f => None,
            c => Some(c),
        })
        .collect();
    let special = |c: u16| matches!(c, 0x13..=0x15);
    loop {
        let (mut out, mut i, mut changed) = (Vec::with_capacity(s.len()), 0, false);
        while i < s.len() {
            if s[i] == 0x13 {
                let mut code_end = i + 1;
                while code_end < s.len() && !special(s[code_end]) {
                    code_end += 1;
                }
                if code_end < s.len() && s[code_end] == 0x14 {
                    code_end += 1;
                }
                let mut result_end = code_end;
                while result_end < s.len() && !special(s[result_end]) {
                    result_end += 1;
                }
                if result_end < s.len() && s[result_end] == 0x15 {
                    out.extend_from_slice(&s[code_end..result_end]);
                    i = result_end + 1;
                    changed = true;
                    continue;
                }
            }
            out.push(s[i]);
            i += 1;
        }
        s = out;
        if !changed {
            break;
        }
    }
    s.retain(|&c| c > 0x07);
    s
}

/// `filter`: typographic spaces, dashes and quotes to ASCII.
fn filter(t: &[u16]) -> String {
    let mapped: Vec<u16> = t
        .iter()
        .map(|&c| match c {
            0x2002 | 0x2003 => u16::from(b' '),
            0x2012..=0x2014 => u16::from(b'-'),
            0x2018 | 0x2019 => u16::from(b'\''),
            0x201c | 0x201d => u16::from(b'"'),
            c => c,
        })
        .collect();
    String::from_utf16_lossy(&mapped)
}

/// `extractDocLegacy`'s text: body, footnotes and endnotes, each trimmed,
/// the non-empty ones joined by a blank line. `Err` with the library's (or
/// the processor's) message.
pub(super) fn doc_text(bytes: &[u8], display: &str) -> Result<String, String> {
    let mut ole = cfb::CompoundFile::open(Cursor::new(bytes)).map_err(|e| e.to_string())?;
    let word = read_stream(&mut ole, "WordDocument")?;
    let magic = u16_at(&word, 0)?;
    if magic != 0xa5ec {
        return Err(format!(
            "This does not seem to be a Word document: Invalid magic number: {magic:x}"
        ));
    }
    let table_name = if u16_at(&word, 0x0a)? & 0x0200 != 0 {
        "1Table"
    } else {
        "0Table"
    };
    let table = read_stream(&mut ole, table_name)?;
    let ccp = |at: i64| u32_at(&word, at);
    let (text, ftn, hdd, atn, edn) = (ccp(0x4c)?, ccp(0x50)?, ccp(0x54)?, ccp(0x5c)?, ccp(0x60)?);
    let mut pieces = pieces(&word, &table)?;
    mark_deletions(&word, &table, &mut pieces)?;
    mark_rows(&word, &table, &mut pieces)?;
    let body = clean(&range(&pieces, 0, text));
    let mut start = text;
    let footnotes = if ftn > 0 {
        clean(&range(&pieces, start, start + ftn - 1))
    } else {
        vec![]
    };
    start += ftn + hdd + atn;
    let endnotes = if edn > 0 {
        clean(&range(&pieces, start, start + edn - 1))
    } else {
        vec![]
    };
    let parts: Vec<String> = [body, footnotes, endnotes]
        .iter()
        .map(|p| filter(p).trim().to_owned())
        .filter(|p| !p.is_empty())
        .collect();
    let joined = parts.join("\n\n").trim().to_owned();
    if joined.encode_utf16().count() < 10 {
        return Err(format!(
            "word-extractor produced no meaningful text for {display}"
        ));
    }
    Ok(joined)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn clean_and_filter_follow_word_extractor() {
        // A field keeps its result, a code-only field goes, nested ones
        // resolve inside out; cell marks become tabs, paragraph marks lines.
        let t = units("a\u{13} HYPERLINK x \u{14}link\u{15}b\u{13}PAGE\u{15}c\u{7}d\re\u{1}");
        assert_eq!(String::from_utf16_lossy(&clean(&t)), "alinkbc\td\ne");
        let nested = units("\u{13}A\u{13}B\u{14}in\u{15}\u{14}out\u{15}!");
        assert_eq!(String::from_utf16_lossy(&clean(&nested)), "out!");
        assert_eq!(
            filter(&units("\u{201c}q\u{201d} \u{2013} \u{2019}")),
            "\"q\" - '"
        );
    }
}
