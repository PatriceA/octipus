//! Check worksheet formula types that Calamine's cell metadata does not expose.

use std::collections::HashMap;
use std::io::BufReader;

use quick_xml::events::{BytesStart, Event};
use zip::{ZipArchive, read::ZipReadOptions};

use super::{File, SheetError, unreadable};

pub(super) struct WorksheetParts {
    zip: ZipArchive<File>,
    entries: HashMap<String, usize>,
    sheets: HashMap<String, String>,
}

fn zip_path(path: &str) -> String {
    path.replace('\\', "/").to_ascii_lowercase()
}

impl WorksheetParts {
    pub(super) fn new(zip: ZipArchive<File>) -> Result<Self, SheetError> {
        let entries = zip
            .file_names_raw()
            .enumerate()
            .filter_map(|(i, path)| Some((zip_path(std::str::from_utf8(path).ok()?), i)))
            .collect();
        let mut parts = Self {
            zip,
            entries,
            sheets: HashMap::new(),
        };
        let mut workbook = None;
        parts.visit("_rels/.rels", b"Relationships", b"Relationship", |e| {
            if attr(e, b"Type")?.is_some_and(|kind| kind.ends_with("/relationships/officeDocument"))
            {
                workbook = attr(e, b"Target")?
                    .map(|target| {
                        quick_xml::escape::unescape(&target)
                            .map(std::borrow::Cow::into_owned)
                            .map_err(unreadable)
                    })
                    .transpose()?;
            }
            Ok(())
        })?;
        let workbook = workbook.ok_or_else(|| unreadable("Workbook relationship is missing"))?;
        let workbook = workbook.strip_prefix('/').unwrap_or(&workbook);
        let (folder, filename) = workbook
            .rfind('/')
            .map_or(("", workbook), |i| workbook.split_at(i + 1));
        let mut relationships = HashMap::new();
        parts.visit(
            &format!("{folder}_rels/{filename}.rels"),
            b"Relationships",
            b"Relationship",
            |e| {
                if let (Some(id), Some(target)) = (attr(e, b"Id")?, attr(e, b"Target")?) {
                    let path = target
                        .strip_prefix('/')
                        .map_or_else(|| format!("{folder}{target}"), str::to_owned);
                    if relationships.insert(id, path).is_some() {
                        return Err(unreadable("Duplicate workbook relationship ID"));
                    }
                }
                Ok(())
            },
        )?;
        let mut sheets = HashMap::new();
        parts.visit(workbook, b"workbook", b"sheet", |e| {
            if let (Some(name), Some(id)) = (attr(e, b"name")?, local_attr(e, b"id")?)
                && let Some(path) = relationships.get(&id)
            {
                let name = quick_xml::escape::unescape(&name).map_err(unreadable)?;
                if sheets.insert(name.into_owned(), path.clone()).is_some() {
                    return Err(unreadable("Duplicate worksheet name"));
                }
            }
            Ok(())
        })?;
        parts.sheets = sheets;
        Ok(parts)
    }

    pub(super) fn check_formulas(&mut self, name: &str) -> Result<(), SheetError> {
        let path = self
            .sheets
            .get(name)
            .ok_or_else(|| unreadable("Worksheet relationship is missing"))?
            .clone();
        self.visit(&path, b"sheetData", b"f", |e| {
            let value = attr(e, b"t")?;
            let value = quick_xml::escape::unescape(value.as_deref().unwrap_or(""))
                .map_err(unreadable)?;
            let kind = match value.trim() {
                "array" => "Array formula",
                "dataTable" => "Data table formula",
                _ => return Ok(()),
            };
            let range = attr(e, b"ref")?.map_or_else(String::new, |range| format!(" at {range}"));
            Err(unreadable(format!("{kind}{range} has a result range that cannot be verified. Paste the calculated results as values and save a copy of the workbook")))
        })
    }

    fn visit(
        &mut self,
        path: &str,
        parent: &[u8],
        tag: &[u8],
        mut found: impl FnMut(&BytesStart<'_>) -> Result<(), SheetError>,
    ) -> Result<(), SheetError> {
        let index = *self
            .entries
            .get(&zip_path(path))
            .ok_or_else(|| unreadable(format!("Workbook part {path:?} is missing")))?;
        let part = self
            .zip
            .by_index_with_options(
                index,
                ZipReadOptions::new().enforce_header_consistency(true),
            )
            .map_err(unreadable)?;
        let mut xml = quick_xml::Reader::from_reader(BufReader::new(part));
        let mut buf = Vec::new();
        let mut inside = false;
        loop {
            buf.clear();
            match xml.read_event_into(&mut buf).map_err(unreadable)? {
                Event::Start(e) if e.local_name().as_ref() == parent => inside = true,
                Event::Empty(e) if e.local_name().as_ref() == parent => return Ok(()),
                Event::End(e) if e.local_name().as_ref() == parent => return Ok(()),
                Event::Start(e) | Event::Empty(e) if inside && e.local_name().as_ref() == tag => {
                    found(&e)?;
                }
                Event::Eof => {
                    return Err(unreadable(format!("Workbook part {path:?} is incomplete")));
                }
                _ => (),
            }
        }
    }
}

fn attr(e: &BytesStart<'_>, name: &[u8]) -> Result<Option<String>, SheetError> {
    attribute(e, |key| key.as_ref() == name)
}

fn local_attr(e: &BytesStart<'_>, name: &[u8]) -> Result<Option<String>, SheetError> {
    attribute(e, |key| key.local_name().as_ref() == name)
}

fn attribute(
    e: &BytesStart<'_>,
    matches: impl Fn(quick_xml::name::QName<'_>) -> bool,
) -> Result<Option<String>, SheetError> {
    for attr in e.attributes() {
        let attr = attr.map_err(unreadable)?;
        if matches(attr.key) {
            return std::str::from_utf8(&attr.value)
                .map(|value| Some(value.to_owned()))
                .map_err(unreadable);
        }
    }
    Ok(None)
}
