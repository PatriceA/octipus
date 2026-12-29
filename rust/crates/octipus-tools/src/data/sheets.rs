//! Spreadsheets from anybody, one cell at a time and within limits: a file of
//! a few kilobytes may hold two cells a table of gigabytes apart, name one
//! long text a million times, or unpack to any size.

use std::collections::BTreeMap;
use std::io::{Cursor, Read as _, Seek, Write};
use std::sync::Arc;

use calamine::{Data, DataRef, Reader as _, Xls, Xlsb, Xlsx};

mod xlsx_parts;

/// The most all parts of one file may expand to together.
const UNPACKED_MAX: u64 = 256 << 20;
/// The most cells of the tables made from one file, empty ones too.
const CELLS_MAX: usize = 5_000_000;
/// The most bytes of text in these cells.
const TEXT_MAX: usize = 128 << 20;
/// The most bytes to read when each sheet is as large as the whole file: any
/// number of sheets may name the same part.
const READ_MAX: u64 = 16 << 30;

/// The cells that hold something, by row and column.
pub type Rows = BTreeMap<u32, BTreeMap<u32, Data>>;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum SheetError {
    #[error("{0}")]
    Unreadable(String),
    #[error("The spreadsheet is too large to read")]
    TooLarge,
}

fn unreadable(e: impl std::fmt::Display) -> SheetError {
    SheetError::Unreadable(e.to_string())
}

fn missing_formula_result((row, col): (u32, u32)) -> SheetError {
    unreadable(format!(
        "Formula at {}{} has no cached result. Recalculate and save the workbook",
        column_letters(col as usize),
        u64::from(row) + 1
    ))
}

/// What is left of the limits.
struct Left {
    cells: usize,
    text: usize,
}

impl Left {
    fn cells(&mut self, n: usize) -> Result<(), SheetError> {
        self.cells = self.cells.checked_sub(n).ok_or(SheetError::TooLarge)?;
        Ok(())
    }

    fn text(&mut self, n: usize) -> Result<(), SheetError> {
        self.text = self.text.checked_sub(n).ok_or(SheetError::TooLarge)?;
        Ok(())
    }
}

/// How an .xls begins.
const COMPOUND_FILE: &[u8] = &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

type File = Cursor<Arc<[u8]>>;

enum Sheets {
    Xls(Xls<File>),
    Xlsx(Xlsx<File>, Box<xlsx_parts::WorksheetParts>),
    Xlsb(Xlsb<File>),
}

/// An open workbook. The limits count for all its sheets together.
pub struct Book {
    sheets: Sheets,
    left: Left,
}

impl Book {
    /// # Errors
    /// It is no xlsx, xlsm, xlsb or xls file, or too large.
    pub fn open(bytes: Vec<u8>) -> Result<Self, SheetError> {
        let mut left = Left {
            cells: CELLS_MAX,
            text: TEXT_MAX,
        };
        // An .xls may hold or end with a zip too, so its beginning decides.
        if bytes.starts_with(COMPOUND_FILE) {
            // calamine builds the whole tables of these when it opens them.
            let file = Cursor::new(measured_xls(&bytes, &mut left)?.into());
            let sheets = Sheets::Xls(calamine::open_workbook_from_rs(file).map_err(unreadable)?);
            return Ok(Self { sheets, left });
        }
        let file = Cursor::new(Arc::<[u8]>::from(bytes));
        let mut zip = zip::ZipArchive::new(file.clone()).map_err(unreadable)?;
        let unpacked = check_unpacked(&mut zip, UNPACKED_MAX)?;
        // Not the OpenDocument reader, which writes repeated cells out at once.
        let (sheets, passes) = match calamine::open_workbook_from_rs(file.clone()) {
            Ok(book) => (
                Sheets::Xlsx(book, Box::new(xlsx_parts::WorksheetParts::new(zip)?)),
                2,
            ),
            Err(e) => {
                let book = calamine::open_workbook_from_rs(file);
                (
                    Sheets::Xlsb(book.map_err(|_: calamine::XlsbError| unreadable(e))?),
                    1,
                )
            }
        };
        let book = Self { sheets, left };
        if (book.sheet_metadata().len() as u64).saturating_mul(unpacked) > READ_MAX / passes {
            return Err(SheetError::TooLarge);
        }
        Ok(book)
    }

    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.sheet_metadata()
            .iter()
            .map(|s| s.name.clone())
            .collect()
    }

    /// The workbook's tabs in source order, including their types.
    #[must_use]
    pub fn sheet_metadata(&self) -> &[calamine::Sheet] {
        match &self.sheets {
            Sheets::Xls(book) => book.sheets_metadata(),
            Sheets::Xlsx(book, _) => book.sheets_metadata(),
            Sheets::Xlsb(book) => book.sheets_metadata(),
        }
    }

    /// The cells of the sheet `name`. The table between its first and last row
    /// and column stays within the limits too.
    ///
    /// # Errors
    /// It cannot be read, is too large, or has a formula without a cached result.
    pub fn rows(&mut self, name: &str) -> Result<Rows, SheetError> {
        let mut rows = Rows::new();
        let left = &mut self.left;
        let mut add = |(row, col): (u32, u32), value: DataRef<'_>| {
            let text = match &value {
                DataRef::Empty => return Ok(()),
                DataRef::SharedString(s) => s.len(),
                DataRef::String(s) | DataRef::DateTimeIso(s) | DataRef::DurationIso(s) => s.len(),
                _ => 0,
            };
            left.text(text)?;
            left.cells(1)?;
            rows.entry(row).or_default().insert(col, value.into());
            Ok(())
        };
        match &mut self.sheets {
            Sheets::Xlsx(book, parts) => {
                parts.check_formulas(name)?;
                let mut cells = book.worksheet_cells_reader(name).map_err(unreadable)?;
                while let Some(cell) = cells
                    .next_cell_with_formula_metadata()
                    .map_err(unreadable)?
                {
                    if cell.formula.is_some() && cell.value == DataRef::Empty {
                        return Err(missing_formula_result(cell.pos));
                    }
                    add(cell.pos, cell.value)?;
                }
            }
            Sheets::Xlsb(book) => {
                let mut cells = book.worksheet_cells_reader(name).map_err(unreadable)?;
                while let Some(cell) = cells.next_cell().map_err(unreadable)? {
                    add(cell.get_position(), cell.get_value().clone())?;
                }
            }
            // `check_xls` counted these.
            Sheets::Xls(book) => {
                let range = book.worksheet_range(name).map_err(unreadable)?;
                let formulas = book.worksheet_formula(name).map_err(unreadable)?;
                let absolute = |row: usize, col: usize, (top, first): (u32, u32)| {
                    let place = |at, from| u32::try_from(at).unwrap_or(u32::MAX) + from;
                    (place(row, top), place(col, first))
                };
                let origin = formulas.start().unwrap_or_default();
                for (row, col, _) in formulas.used_cells() {
                    let pos = absolute(row, col, origin);
                    if matches!(range.get_value(pos), None | Some(Data::Empty)) {
                        return Err(missing_formula_result(pos));
                    }
                }
                let (top, first) = range.start().unwrap_or_default();
                for (row, col, value) in range.used_cells() {
                    let (row, col) = absolute(row, col, (top, first));
                    rows.entry(row).or_default().insert(col, value.clone());
                }
                return Ok(rows);
            }
        }
        if let Some((first, last)) = columns(&rows) {
            let columns = (last - first) as usize + 1;
            let used: usize = rows.values().map(BTreeMap::len).sum();
            left.cells(rows.len().saturating_mul(columns) - used)?;
        }
        Ok(rows)
    }
}

/// The first and the last used column.
#[must_use]
pub fn columns(rows: &Rows) -> Option<(u32, u32)> {
    let first = rows.values().filter_map(|r| r.keys().next()).min()?;
    let last = rows.values().filter_map(|r| r.keys().next_back()).max()?;
    Some((*first, *last))
}

/// Excel's column letters for a zero-based column index.
#[must_use]
pub fn column_letters(mut index: usize) -> String {
    let mut name = String::new();
    loop {
        name.insert(0, char::from(b'A' + u8::try_from(index % 26).unwrap_or(0)));
        if index < 26 {
            return name;
        }
        index = index / 26 - 1;
    }
}

/// Unpack all parts and count: the sizes a zip declares can lie, and a part
/// with a wrong checksum fails only after its last byte.
fn check_unpacked(
    zip: &mut zip::ZipArchive<impl std::io::Read + Seek>,
    limit: u64,
) -> Result<u64, SheetError> {
    struct Count(u64);
    impl Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len() as u64;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    for i in 0..zip.len() {
        let Ok(part) = zip.by_index(i) else { continue };
        let _ = std::io::copy(&mut part.take(limit + 1 - count.0), &mut count);
        if count.0 > limit {
            return Err(SheetError::TooLarge);
        }
    }
    Ok(count.0)
}

// ─── The old binary format ──────────────────────────────────────────────────

const BOF: u16 = 0x0809;
const EOF: u16 = 0x000A;
const CONTINUE: u16 = 0x003C;
const SHEET: u16 = 0x0085;
const TEXTS: u16 = 0x00FC;
const TEXT_CELL: u16 = 0x00FD;
const FORMULA: u16 = 0x0006;

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// The records of a workbook stream: kind and content.
fn records(mut stream: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        let kind = u16_at(stream, 0)?;
        let end = 4 + usize::from(u16_at(stream, 2)?);
        let data = stream.get(4..end)?;
        stream = &stream[end..];
        Some((kind, data))
    })
}

/// Refuse an .xls whose tables are too large, without making them. Returns a
/// file with nothing but the measured stream: calamine finds streams in its own
/// way, and could take another one.
fn measured_xls(bytes: &[u8], left: &mut Left) -> Result<Vec<u8>, SheetError> {
    let mut file = cfb::CompoundFile::open(Cursor::new(bytes)).map_err(unreadable)?;
    let name = ["Workbook", "Book"].into_iter().find(|n| file.is_stream(n));
    let name = name.ok_or_else(|| unreadable("The file holds no spreadsheet"))?;
    let mut stream = Vec::new();
    let part = file.open_stream(name).map_err(unreadable)?;
    // A stream is a part of the file, so no larger.
    part.take(bytes.len() as u64)
        .read_to_end(&mut stream)
        .map_err(unreadable)?;
    let mut lengths = Vec::new();
    let mut texts: Option<Vec<&[u8]>> = None;
    let mut sheets = Vec::new();
    for (kind, data) in records(&stream) {
        match (kind, &mut texts) {
            (CONTINUE, Some(parts)) => parts.push(data),
            (EOF, _) => break,
            (TEXTS, None) => texts = Some(vec![data]),
            (_, parts) => {
                if let Some(parts) = parts.take() {
                    lengths = text_lengths(&parts);
                }
                if kind == SHEET {
                    sheets.extend(u32_at(data, 0));
                }
            }
        }
    }
    if let Some(parts) = texts {
        lengths = text_lengths(&parts);
    }
    // Two sheets may name the same place, and are read twice.
    for at in sheets {
        check_xls_sheet(
            stream.get(at as usize..).unwrap_or_default(),
            &lengths,
            left,
        )?;
    }
    let mut out = cfb::CompoundFile::create(Cursor::new(Vec::new())).map_err(unreadable)?;
    out.create_stream(name)
        .and_then(|mut part| part.write_all(&stream))
        .map_err(unreadable)?;
    out.flush().map_err(unreadable)?;
    Ok(out.into_inner().into_inner())
}

fn check_xls_sheet(stream: &[u8], lengths: &[usize], left: &mut Left) -> Result<(), SheetError> {
    let (mut top, mut bottom, mut first, mut last) = (u16::MAX, 0, u16::MAX, 0);
    let (mut formulas, mut shared) = (0_usize, 0_usize);
    let mut inside = 0_u32;
    for (kind, data) in records(stream) {
        // For the texts in it, and for the time to read it once more.
        left.text(4 + data.len())?;
        match kind {
            BOF => inside += 1,
            EOF if inside <= 1 => break,
            EOF => inside -= 1,
            // Number, label, rich text, boolean, small number and row of them.
            FORMULA | TEXT_CELL | 0x0203 | 0x0204 | 0x00D6 | 0x0205 | 0x027E | 0x00BD => {
                let (Some(row), Some(col)) = (u16_at(data, 0), u16_at(data, 2)) else {
                    continue;
                };
                (top, bottom) = (row.min(top), row.max(bottom));
                (first, last) = (col.min(first), col.max(last));
                if kind == 0x00BD {
                    // Each has six bytes, between the place and the last column.
                    let more = data.len().saturating_sub(6) / 6;
                    let end = usize::from(col) + more;
                    last = last.max(u16::try_from(end).unwrap_or(u16::MAX));
                }
                if kind == TEXT_CELL {
                    let text = u32_at(data, 6).and_then(|i| lengths.get(i as usize));
                    left.text(text.copied().unwrap_or(0))?;
                }
                formulas += usize::from(kind == FORMULA);
            }
            // A formula for many cells, written out for each.
            0x04BC | 0x0221 => shared = shared.max(data.len()),
            _ => {}
        }
    }
    left.text(formulas.saturating_mul(shared))?;
    if top <= bottom && first <= last {
        left.cells((usize::from(bottom - top) + 1) * (usize::from(last - first) + 1))?;
    }
    Ok(())
}

/// The most bytes each shared text can take. It may go on in the next part,
/// which then says again whether its characters have one byte or two.
fn text_lengths(parts: &[&[u8]]) -> Vec<usize> {
    let mut parts = parts.iter().copied();
    let mut now = parts
        .next()
        .unwrap_or_default()
        .get(8..)
        .unwrap_or_default();
    let mut out = Vec::new();
    loop {
        if now.is_empty() {
            match parts.next() {
                Some(part) => now = part,
                None => return out,
            }
        }
        let (Some(chars), Some(&flags)) = (u16_at(now, 0), now.get(2)) else {
            return out;
        };
        out.push(usize::from(chars) * 3);
        let mut at = 3;
        let mut after = 0;
        if flags & 8 != 0 {
            after += 4 * usize::from(u16_at(now, at).unwrap_or(0));
            at += 2;
        }
        if flags & 4 != 0 {
            after += u32_at(now, at).unwrap_or(0) as usize;
            at += 4;
        }
        now = now.get(at..).unwrap_or_default();
        let mut chars = usize::from(chars);
        let mut wide = flags & 1 != 0;
        loop {
            let size = if wide { 2 } else { 1 };
            let here = chars.min(now.len() / size);
            now = now.get(here * size..).unwrap_or_default();
            chars -= here;
            if chars == 0 {
                break;
            }
            let Some(part) = parts.next() else { return out };
            wide = part.first().is_some_and(|flags| flags & 1 != 0);
            now = part.get(1..).unwrap_or_default();
        }
        while after > 0 {
            let here = after.min(now.len());
            now = &now[here..];
            after -= here;
            if after > 0 {
                let Some(part) = parts.next() else { return out };
                now = part;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xlsx(sheet: &str, texts: &str) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let main = "xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"";
        let rel = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
        let package = "http://schemas.openxmlformats.org/package/2006/relationships";
        for (name, body) in [
            ("[Content_Types].xml", "<Types/>".to_owned()),
            (
                "_rels/.rels",
                format!(
                    "<Relationships xmlns=\"{package}\"><Relationship Id=\"r1\" \
                     Type=\"{rel}/officeDocument\" Target=\"xl/workbook.xml\"/></Relationships>"
                ),
            ),
            (
                "xl/workbook.xml",
                format!(
                    "<workbook {main} xmlns:r=\"{rel}\"><sheets>\
                     <sheet name=\"A\" sheetId=\"1\" r:id=\"r1\"/></sheets></workbook>"
                ),
            ),
            (
                "xl/_rels/workbook.xml.rels",
                format!(
                    "<Relationships xmlns=\"{package}\">\
                     <Relationship Id=\"r1\" Type=\"{rel}/worksheet\" Target=\"worksheets/a.xml\"/>\
                     <Relationship Id=\"r2\" Type=\"{rel}/sharedStrings\" Target=\"sharedStrings.xml\"/>\
                     </Relationships>"
                ),
            ),
            (
                "xl/worksheets/a.xml",
                format!("<worksheet {main}><sheetData>{sheet}</sheetData></worksheet>"),
            ),
            (
                "xl/sharedStrings.xml",
                format!("<sst {main}><si><t>{texts}</t></si></sst>"),
            ),
        ] {
            let packed = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zip.start_file(name, packed).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    fn read(bytes: Vec<u8>) -> Result<Rows, SheetError> {
        let mut book = Book::open(bytes)?;
        let name = book.names()[0].clone();
        book.rows(&name)
    }

    #[test]
    fn array_and_table_formula_ranges_are_refused_even_when_the_anchor_is_cached() {
        for kind in ["array", "dataTable", "&#97;rray"] {
            for follower in ["", "<c r=\"B3\"/>", "<c r=\"B3\"><v>2</v></c>"] {
                let sheet = format!(
                    r#"<row r="2"><c r="B2"><f t="{kind}" ref="B2:B3">ROW(A1:A2)</f><v>1</v></c></row>
                   <row r="3"><c r="A3"><v>7</v></c>{follower}</row>"#
                );
                let error = read(xlsx(&sheet, "x")).unwrap_err().to_string();
                assert!(error.contains("B2:B3"), "{error}");
                assert!(
                    error.contains("Paste the calculated results as values"),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn two_cells_far_apart_and_no_table_between() {
        let far = "<row r=\"1\"><c r=\"A1\"><v>1</v></c></row>\
                   <row r=\"1048576\"><c r=\"CQ1048576\" t=\"s\"><v>0</v></c></row>";
        let rows = read(xlsx(far, "x")).unwrap();
        assert_eq!(rows[&1_048_575][&94], Data::String("x".into()));
        assert_eq!(columns(&rows), Some((0, 94)));
    }

    #[test]
    fn a_table_far_too_wide_or_a_text_far_too_often_is_refused() {
        let wide: Vec<_> = (2..=1_000)
            .map(|r| format!("<row r=\"{r}\"><c r=\"XFD{r}\"><v>1</v></c></row>"))
            .collect();
        let first = "<row r=\"1\"><c r=\"A1\"><v>1</v></c></row>";
        let wide = first.to_owned() + &wide.concat();
        assert_eq!(read(xlsx(&wide, "x")), Err(SheetError::TooLarge));
        let often: Vec<_> = (1..=300)
            .map(|r| format!("<row r=\"{r}\"><c r=\"A{r}\" t=\"s\"><v>0</v></c></row>"))
            .collect();
        let often = often.concat();
        let long = "x".repeat(500_000);
        assert_eq!(read(xlsx(&often, &long)), Err(SheetError::TooLarge));
        assert_eq!(read(xlsx(&often, "x")).unwrap().len(), 300);
    }

    #[test]
    fn a_wrong_checksum_does_not_hide_a_size() {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let stored = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.start_file("a", stored).unwrap();
        zip.write_all(&[b'x'; 1_000]).unwrap();
        let mut bytes = zip.finish().unwrap().into_inner();
        let at = bytes.windows(9).position(|w| w == [b'x'; 9]).unwrap();
        bytes[at] = b'y';
        let mut zip = zip::ZipArchive::new(Cursor::new(&bytes)).unwrap();
        assert_eq!(check_unpacked(&mut zip, 1_000), Ok(1_000));
        assert_eq!(check_unpacked(&mut zip, 999), Err(SheetError::TooLarge));
    }

    #[test]
    fn an_opendocument_file_is_not_opened() {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let kind = "application/vnd.oasis.opendocument.spreadsheet";
        let cells = "<office:document-content><office:body><office:spreadsheet>\
            <table:table table:name=\"A\"><table:table-row><table:table-cell \
            office:value-type=\"string\"><text:p>x</text:p></table:table-cell></table:table-row>\
            </table:table></office:spreadsheet></office:body></office:document-content>";
        for (name, body) in [
            ("mimetype", kind),
            ("[Content_Types].xml", "<Types/>"),
            ("META-INF/manifest.xml", "<manifest:manifest/>"),
            ("content.xml", cells),
        ] {
            let packed = zip::write::SimpleFileOptions::default();
            zip.start_file(name, packed).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        let file = zip.finish().unwrap().into_inner();
        let auto = calamine::open_workbook_auto_from_rs(Cursor::new(file.clone()));
        assert!(matches!(auto, Ok(calamine::Sheets::Ods(_))));
        assert!(Book::open(file).is_err());
    }

    fn record(kind: u16, data: &[u8]) -> Vec<u8> {
        let len = u16::try_from(data.len()).unwrap();
        [&kind.to_le_bytes()[..], &len.to_le_bytes(), data].concat()
    }

    /// An .xls with the shared texts in `texts` and one sheet of `cells`.
    fn xls(texts: &[Vec<u8>], cells: &[Vec<u8>]) -> Vec<u8> {
        let bof = record(BOF, &[&[0, 6, 5, 0][..], &[0; 12]].concat());
        let mut head = [bof.clone(), texts.concat()].concat();
        let at = u32::try_from(head.len() + 4 + 9 + 4).unwrap();
        let sheet = [&at.to_le_bytes()[..], &[0, 0, 1, 0, b'A']].concat();
        head.extend(record(SHEET, &sheet));
        head.extend(record(EOF, &[]));
        head.extend([bof, cells.concat(), record(EOF, &[])].concat());
        let mut file = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
        file.create_stream("Workbook")
            .unwrap()
            .write_all(&head)
            .unwrap();
        file.into_inner().into_inner()
    }

    fn text_cell(row: u16, col: u16, text: u32) -> Vec<u8> {
        let place = [row.to_le_bytes(), col.to_le_bytes(), [0, 0]].concat();
        record(TEXT_CELL, &[&place[..], &text.to_le_bytes()].concat())
    }

    #[test]
    fn an_old_file_is_measured_before_its_tables_are_made() {
        // Five letters that go on in the next record, then two wide ones.
        let head = [&[0; 8][..], &[5, 0, 0], b"abc"].concat();
        let texts = [
            record(TEXTS, &head),
            record(
                CONTINUE,
                &[&[0][..], b"de", &[2, 0, 1, b'x', 0, b'y', 0]].concat(),
            ),
        ];
        assert_eq!(
            text_lengths(&[&head, &texts[1][4..]]),
            [15, 6],
            "in bytes, at most"
        );
        let rows = read(xls(&texts, &[text_cell(0, 0, 0), text_cell(2, 1, 1)])).unwrap();
        assert_eq!(rows[&0][&0], Data::String("abcde".into()));
        assert_eq!(rows[&2][&1], Data::String("xy".into()));
        let far = [text_cell(0, 0, 0), text_cell(65_535, 1_500, 1)];
        assert_eq!(read(xls(&texts, &far)), Err(SheetError::TooLarge));
        let long = [&[0; 8][..], &[0xFF, 0x1F, 0], &[b'x'; 0x1FFF]].concat();
        let often: Vec<_> = (0..6_000).map(|row| text_cell(row, 0, 0)).collect();
        let long = [record(TEXTS, &long)];
        assert_eq!(read(xls(&long, &often)), Err(SheetError::TooLarge));
        assert_eq!(read(xls(&long, &often[..99])).unwrap().len(), 99);
        // A zip in or after it changes nothing.
        let both = [xls(&texts, &far), xlsx("", "x")].concat();
        assert_eq!(read(both), Err(SheetError::TooLarge));
        assert!(Book::open(b"no spreadsheet".to_vec()).is_err());
    }
}
