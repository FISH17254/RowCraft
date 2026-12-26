use crate::engine::batch_writer::{format_sql_literal, format_table_ref};
use crate::engine::smart_search::quote_ident;
use crate::model::{CellValue, ColumnInfo, DbKind};
use anyhow::Result;
use std::path::Path;

pub fn export_to_csv(columns: &[ColumnInfo], rows: &[Vec<CellValue>], path: &Path) -> Result<usize> {
    let mut wtr = csv::Writer::from_path(path)?;
    let headers: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
    wtr.write_record(&headers)?;
    for row in rows {
        let rec: Vec<&str> = row
            .iter()
            .map(|c| match c {
                CellValue::Null => "",
                CellValue::Text(s) => s.as_str(),
                CellValue::Bytes(h) => h.as_str(),
            })
            .collect();
        wtr.write_record(&rec)?;
    }
    wtr.flush()?;
    Ok(rows.len())
}

pub fn export_to_json(
    columns: &[ColumnInfo],
    rows: &[Vec<CellValue>],
    path: &Path,
) -> Result<usize> {
    let mut arr = Vec::with_capacity(rows.len());
    for row in rows {
        let mut obj = serde_json::Map::new();
        for (i, col) in columns.iter().enumerate() {
            let val = match row.get(i) {
                Some(CellValue::Bytes(h)) => serde_json::Value::String(format!("0x{}", h)),
                Some(CellValue::Text(s)) => {
                    if col.is_boolean_type() {
                        match s.to_lowercase().as_str() {
                            "true" | "1" | "t" => serde_json::Value::Bool(true),
                            "false" | "0" | "f" => serde_json::Value::Bool(false),
                            _ => serde_json::Value::String(s.clone()),
                        }
                    } else if col.is_integer_type() {
                        if let Ok(n) = s.parse::<i64>() {
                            serde_json::Value::Number(n.into())
                        } else {
                            serde_json::Value::String(s.clone())
                        }
                    } else if col.is_float_type() {
                        if let Ok(f) = s.parse::<f64>() {
                            serde_json::Number::from_f64(f)
                                .map(serde_json::Value::Number)
                                .unwrap_or_else(|| serde_json::Value::String(s.clone()))
                        } else {
                            serde_json::Value::String(s.clone())
                        }
                    } else {
                        serde_json::Value::String(s.clone())
                    }
                }
                _ => serde_json::Value::Null,
            };
            obj.insert(col.name.clone(), val);
        }
        arr.push(serde_json::Value::Object(obj));
    }
    let json = serde_json::to_string_pretty(&arr)?;
    std::fs::write(path, json)?;
    Ok(rows.len())
}

/// Export rows as batched multi-row SQL INSERT statements (fast importable SQL dump).
pub fn export_to_sql_inserts(
    kind: DbKind,
    schema: &str,
    table: &str,
    columns: &[ColumnInfo],
    rows: &[Vec<CellValue>],
    path: &Path,
) -> Result<usize> {
    let table_ref = format_table_ref(schema, table, kind);
    let col_list: Vec<String> = columns.iter().map(|c| quote_ident(&c.name, kind)).collect();
    let mut out = String::new();
    out.push_str(&format!(
        "-- RowCraft SQL Export: {} ({} rows)\n\n",
        table_ref,
        rows.len()
    ));

    for chunk in rows.chunks(200) {
        let mut tuples = Vec::with_capacity(chunk.len());
        for row in chunk {
            let vals: Vec<String> = columns
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let v = row.get(i).unwrap_or(&CellValue::Null);
                    format_sql_literal(v, Some(c), kind)
                })
                .collect();
            tuples.push(format!("({})", vals.join(", ")));
        }
        out.push_str(&format!(
            "INSERT INTO {} ({})\nVALUES\n  {};\n\n",
            table_ref,
            col_list.join(", "),
            tuples.join(",\n  ")
        ));
    }
    std::fs::write(path, out)?;
    Ok(rows.len())
}

/// Import rows from a CSV file matching target table columns by header name (or position fallback).
pub fn import_from_csv(path: &Path, target_columns: &[ColumnInfo]) -> Result<Vec<Vec<CellValue>>> {
    let mut rdr = csv::Reader::from_path(path)?;
    let headers: Vec<String> = rdr.headers()?.iter().map(|s| s.trim().to_string()).collect();
    let mut rows_out = Vec::new();

    for rec in rdr.records() {
        let rec = rec?;
        let mut row = vec![CellValue::Null; target_columns.len()];
        for (ti, col) in target_columns.iter().enumerate() {
            let src_idx = headers
                .iter()
                .position(|h| h.eq_ignore_ascii_case(&col.name))
                .or(if ti < rec.len() && headers.is_empty() {
                    Some(ti)
                } else {
                    None
                });
            if let Some(si) = src_idx {
                if let Some(val) = rec.get(si) {
                    if !val.is_empty() && !val.eq_ignore_ascii_case("NULL") {
                        row[ti] = CellValue::Text(val.to_string());
                    }
                }
            }
        }
        rows_out.push(row);
    }
    Ok(rows_out)
}

/// Import rows from a JSON array of objects matching target columns.
pub fn import_from_json(path: &Path, target_columns: &[ColumnInfo]) -> Result<Vec<Vec<CellValue>>> {
    let text = std::fs::read_to_string(path)?;
    let val: serde_json::Value = serde_json::from_str(&text)?;
    let arr = val
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("JSON 根节点必须是数组 ([{{...}}])"))?;

    let mut rows_out = Vec::with_capacity(arr.len());
    for item in arr {
        let mut row = vec![CellValue::Null; target_columns.len()];
        if let Some(obj) = item.as_object() {
            for (ti, col) in target_columns.iter().enumerate() {
                let found = obj
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(&col.name))
                    .map(|(_, v)| v);
                if let Some(v) = found {
                    row[ti] = match v {
                        serde_json::Value::Null => CellValue::Null,
                        serde_json::Value::String(s) => CellValue::Text(s.clone()),
                        serde_json::Value::Bool(b) => CellValue::Text(b.to_string()),
                        serde_json::Value::Number(n) => CellValue::Text(n.to_string()),
                        other => CellValue::Text(other.to_string()),
                    };
                }
            }
        }
        rows_out.push(row);
    }
    Ok(rows_out)
}

/// Parse TSV / Excel clipboard text into a 2D grid of cell values for ultra-fast batch pasting!
pub fn parse_clipboard_grid(text: &str) -> Vec<Vec<CellValue>> {
    let mut rows = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let cols: Vec<CellValue> = line
            .split('\t')
            .map(|cell| {
                let trimmed = cell.trim_end_matches('\r');
                if trimmed == "NULL" || trimmed == "\\N" {
                    CellValue::Null
                } else {
                    CellValue::Text(trimmed.to_string())
                }
            })
            .collect();
        rows.push(cols);
    }
    rows
}

/// Format selected grid rows as Excel-compatible TSV for clipboard copy.
pub fn format_rows_as_tsv(columns: &[ColumnInfo], rows: &[Vec<CellValue>], include_header: bool) -> String {
    let mut lines = Vec::new();
    if include_header {
        lines.push(
            columns
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
                .join("\t"),
        );
    }
    for row in rows {
        lines.push(
            row.iter()
                .map(|c| match c {
                    CellValue::Null => "NULL",
                    CellValue::Text(s) => s.as_str(),
                    CellValue::Bytes(h) => h.as_str(),
                })
                .collect::<Vec<_>>()
                .join("\t"),
        );
    }
    lines.join("\n")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Xlsx,
    Csv,
    Json,
    SqlInsert,
}

impl ExportFormat {
    pub fn label(&self) -> &'static str {
        match self {
            ExportFormat::Xlsx => "Excel (.xlsx)",
            ExportFormat::Csv => "CSV (.csv)",
            ExportFormat::Json => "JSON (.json)",
            ExportFormat::SqlInsert => "SQL INSERT (.sql)",
        }
    }

    pub fn ext(&self) -> &'static str {
        match self {
            ExportFormat::Xlsx => "xlsx",
            ExportFormat::Csv => "csv",
            ExportFormat::Json => "json",
            ExportFormat::SqlInsert => "sql",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportHeaderMode {
    ColumnName,
    CommentOrName,
    NameAndComment,
}

impl ExportHeaderMode {
    pub fn label(&self) -> &'static str {
        match self {
            ExportHeaderMode::ColumnName => "字段名",
            ExportHeaderMode::CommentOrName => "优先用注释",
            ExportHeaderMode::NameAndComment => "字段名 (注释)",
        }
    }

    pub fn format_header(&self, col: &ColumnInfo) -> String {
        let cmt = col.comment.trim();
        match self {
            ExportHeaderMode::ColumnName => col.name.clone(),
            ExportHeaderMode::CommentOrName => {
                if cmt.is_empty() { col.name.clone() } else { cmt.to_string() }
            }
            ExportHeaderMode::NameAndComment => {
                if cmt.is_empty() { col.name.clone() } else { format!("{} ({})", col.name, cmt) }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub format: ExportFormat,
    pub include_headers: bool,
    pub header_mode: ExportHeaderMode,
    pub csv_delimiter: u8,
    pub json_pretty: bool,
    pub sheet_name: String,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            format: ExportFormat::Xlsx,
            include_headers: true,
            header_mode: ExportHeaderMode::ColumnName,
            csv_delimiter: b',',
            json_pretty: true,
            sheet_name: "Sheet1".to_string(),
        }
    }
}

/// Export selected columns & rows using user-chosen format (XLSX / CSV / JSON / SQL INSERT) and options.
pub fn export_with_options(
    kind: DbKind,
    schema: &str,
    table: &str,
    all_columns: &[ColumnInfo],
    selected_col_indices: &[usize],
    rows: &[Vec<CellValue>],
    opts: &ExportOptions,
    path: &Path,
) -> Result<(usize, usize)> {
    let cols: Vec<ColumnInfo> = selected_col_indices
        .iter()
        .filter_map(|&i| all_columns.get(i).cloned())
        .collect();
    if cols.is_empty() {
        anyhow::bail!("请至少选择 1 个导出列");
    }
    let projected_rows: Vec<Vec<CellValue>> = rows
        .iter()
        .map(|r| {
            selected_col_indices
                .iter()
                .map(|&ci| r.get(ci).cloned().unwrap_or(CellValue::Null))
                .collect()
        })
        .collect();

    let header_labels: Vec<String> = cols
        .iter()
        .map(|c| opts.header_mode.format_header(c))
        .collect();

    match opts.format {
        ExportFormat::Xlsx => {
            export_to_xlsx(
                &cols,
                &header_labels,
                &projected_rows,
                opts.include_headers,
                &opts.sheet_name,
                path,
            )?;
        }
        ExportFormat::Csv => {
            // Write UTF-8 BOM so Microsoft Excel on Windows displays Chinese CSV without mojibake!
            let mut buf = vec![0xEFu8, 0xBB, 0xBF];
            {
                let mut wtr = csv::WriterBuilder::new()
                    .delimiter(opts.csv_delimiter)
                    .from_writer(&mut buf);
                if opts.include_headers {
                    wtr.write_record(&header_labels)?;
                }
                for row in &projected_rows {
                    let rec: Vec<&str> = row
                        .iter()
                        .map(|c| match c {
                            CellValue::Null => "",
                            CellValue::Text(s) => s.as_str(),
                            CellValue::Bytes(h) => h.as_str(),
                        })
                        .collect();
                    wtr.write_record(&rec)?;
                }
                wtr.flush()?;
            }
            std::fs::write(path, buf)?;
        }
        ExportFormat::Json => {
            let mut arr = Vec::with_capacity(projected_rows.len());
            for row in &projected_rows {
                let mut obj = serde_json::Map::new();
                for (i, col) in cols.iter().enumerate() {
                    let key = if opts.include_headers {
                        header_labels[i].clone()
                    } else {
                        col.name.clone()
                    };
                    let val = match row.get(i) {
                        Some(CellValue::Bytes(h)) => serde_json::Value::String(format!("0x{}", h)),
                        Some(CellValue::Text(s)) => {
                            if col.is_boolean_type() {
                                match s.to_lowercase().as_str() {
                                    "true" | "1" | "t" => serde_json::Value::Bool(true),
                                    "false" | "0" | "f" => serde_json::Value::Bool(false),
                                    _ => serde_json::Value::String(s.clone()),
                                }
                            } else if col.is_integer_type() {
                                s.parse::<i64>()
                                    .map(|n| serde_json::Value::Number(n.into()))
                                    .unwrap_or_else(|_| serde_json::Value::String(s.clone()))
                            } else if col.is_float_type() {
                                s.parse::<f64>()
                                    .ok()
                                    .and_then(serde_json::Number::from_f64)
                                    .map(serde_json::Value::Number)
                                    .unwrap_or_else(|| serde_json::Value::String(s.clone()))
                            } else {
                                serde_json::Value::String(s.clone())
                            }
                        }
                        _ => serde_json::Value::Null,
                    };
                    obj.insert(key, val);
                }
                arr.push(serde_json::Value::Object(obj));
            }
            let json = if opts.json_pretty {
                serde_json::to_string_pretty(&arr)?
            } else {
                serde_json::to_string(&arr)?
            };
            std::fs::write(path, json)?;
        }
        ExportFormat::SqlInsert => {
            export_to_sql_inserts(kind, schema, table, &cols, &projected_rows, path)?;
        }
    }

    Ok((projected_rows.len(), cols.len()))
}

/// Pure-Rust Native Excel OpenXML (`.xlsx`) writer — zero C dependencies, opens cleanly in Excel, WPS & LibreOffice!
pub fn export_to_xlsx(
    columns: &[ColumnInfo],
    header_labels: &[String],
    rows: &[Vec<CellValue>],
    include_headers: bool,
    sheet_name: &str,
    path: &Path,
) -> Result<usize> {
    let clean_sheet: String = sheet_name
        .chars()
        .filter(|c| !matches!(c, '\\' | '/' | '?' | '*' | '[' | ']' | ':'))
        .take(31)
        .collect();
    let clean_sheet = if clean_sheet.trim().is_empty() {
        "Sheet1".to_string()
    } else {
        clean_sheet
    };

    // Compute approximate Excel column widths (in character units)
    let mut col_widths: Vec<f32> = columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let h = header_labels.get(i).map(|s| s.as_str()).unwrap_or(c.name.as_str());
            excel_display_width(h).max(8.0)
        })
        .collect();
    for row in rows.iter().take(500) {
        for (ci, val) in row.iter().enumerate() {
            if let Some(slot) = col_widths.get_mut(ci) {
                if let CellValue::Text(s) = val {
                    let w = excel_display_width(s).min(48.0);
                    if w > *slot {
                        *slot = w;
                    }
                }
            }
        }
    }

    // Build xl/worksheets/sheet1.xml
    let mut sheet_xml = String::with_capacity(4096 + rows.len() * columns.len() * 32);
    sheet_xml.push_str(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\n",
    );
    if !col_widths.is_empty() {
        sheet_xml.push_str("<cols>");
        for (i, w) in col_widths.iter().enumerate() {
            let col_num = i + 1;
            sheet_xml.push_str(&format!(
                "<col min=\"{}\" max=\"{}\" width=\"{:.1}\" customWidth=\"1\"/>",
                col_num,
                col_num,
                (*w + 3.0).clamp(10.0, 52.0)
            ));
        }
        sheet_xml.push_str("</cols>\n");
    }
    sheet_xml.push_str("<sheetData>\n");

    let mut excel_row_idx: usize = 1;
    if include_headers {
        sheet_xml.push_str(&format!("<row r=\"{}\" ht=\"22\" customHeight=\"1\">", excel_row_idx));
        for (ci, col) in columns.iter().enumerate() {
            let lbl = header_labels.get(ci).map(|s| s.as_str()).unwrap_or(col.name.as_str());
            let cell_ref = format!("{}{}", excel_col_letter(ci), excel_row_idx);
            sheet_xml.push_str(&format!(
                "<c r=\"{}\" s=\"1\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{}</t></is></c>",
                cell_ref,
                xml_escape(lbl)
            ));
        }
        sheet_xml.push_str("</row>\n");
        excel_row_idx += 1;
    }

    for row in rows {
        sheet_xml.push_str(&format!("<row r=\"{}\">", excel_row_idx));
        for (ci, col) in columns.iter().enumerate() {
            let cell_ref = format!("{}{}", excel_col_letter(ci), excel_row_idx);
            match row.get(ci) {
                Some(CellValue::Bytes(h)) => {
                    sheet_xml.push_str(&format!(
                        "<c r=\"{}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">0x{}</t></is></c>",
                        cell_ref,
                        xml_escape(h)
                    ));
                }
                Some(CellValue::Text(s)) => {
                    let trimmed = s.trim();
                    let is_safe_num = col.is_numeric_type()
                        && !trimmed.is_empty()
                        && trimmed.len() <= 15 // Avoid Excel scientific-notation precision loss on long IDs!
                        && trimmed.parse::<f64>().map(|n| n.is_finite()).unwrap_or(false);
                    if is_safe_num {
                        sheet_xml.push_str(&format!("<c r=\"{}\"><v>{}</v></c>", cell_ref, trimmed));
                    } else {
                        sheet_xml.push_str(&format!(
                            "<c r=\"{}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{}</t></is></c>",
                            cell_ref,
                            xml_escape(s)
                        ));
                    }
                }
                _ => {}
            }
        }
        sheet_xml.push_str("</row>\n");
        excel_row_idx += 1;
    }
    sheet_xml.push_str("</sheetData>\n</worksheet>");

    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
</Types>"#;

    let root_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;

    let workbook_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" \
         xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">\n\
         <sheets><sheet name=\"{}\" sheetId=\"1\" r:id=\"rId1\"/></sheets>\n\
         </workbook>",
        xml_escape(&clean_sheet)
    );

    let workbook_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>"#;

    let styles_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="2">
    <font><sz val="11"/><name val="Microsoft YaHei"/></font>
    <font><b/><sz val="11"/><color rgb="FF1A2433"/><name val="Microsoft YaHei"/></font>
  </fonts>
  <fills count="3">
    <fill><patternFill patternType="none"/></fill>
    <fill><patternFill patternType="gray125"/></fill>
    <fill><patternFill patternType="solid"><fgColor rgb="FFF1F7FE"/><bgColor indexed="64"/></patternFill></fill>
  </fills>
  <borders count="2">
    <border><left/><right/><top/><bottom/><diagonal/></border>
    <border>
      <left style="thin"><color rgb="FFD4E3F4"/></left>
      <right style="thin"><color rgb="FFD4E3F4"/></right>
      <top style="thin"><color rgb="FFD4E3F4"/></top>
      <bottom style="thin"><color rgb="FFD4E3F4"/></bottom>
      <diagonal/>
    </border>
  </borders>
  <cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>
  <cellXfs count="2">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
    <xf numFmtId="0" fontId="1" fillId="2" borderId="1" xfId="0" applyFont="1" applyFill="1" applyBorder="1" applyAlignment="1">
      <alignment horizontal="center" vertical="center"/>
    </xf>
  </cellXfs>
</styleSheet>"#;

    let entries: Vec<(&str, &[u8])> = vec![
        ("[Content_Types].xml", content_types.as_bytes()),
        ("_rels/.rels", root_rels.as_bytes()),
        ("xl/workbook.xml", workbook_xml.as_bytes()),
        ("xl/_rels/workbook.xml.rels", workbook_rels.as_bytes()),
        ("xl/styles.xml", styles_xml.as_bytes()),
        ("xl/worksheets/sheet1.xml", sheet_xml.as_bytes()),
    ];
    let zip_bytes = build_store_zip(&entries);
    std::fs::write(path, zip_bytes)?;
    Ok(rows.len())
}

fn excel_col_letter(mut idx: usize) -> String {
    let mut chars = Vec::new();
    loop {
        let rem = idx % 26;
        chars.push((b'A' + rem as u8) as char);
        if idx < 26 {
            break;
        }
        idx = idx / 26 - 1;
    }
    chars.into_iter().rev().collect()
}

fn excel_display_width(s: &str) -> f32 {
    let mut w = 0.0_f32;
    for ch in s.chars().take(60) {
        if ch == '\n' || ch == '\r' {
            break;
        }
        w += if ch.is_ascii() { 1.0 } else { 2.0 };
    }
    w
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if (c as u32) < 0x20 && c != '\t' && c != '\n' && c != '\r' => {}
            c => out.push(c),
        }
    }
    out
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/// Minimal standards-compliant PKZIP (STORE method 0, UTF-8 names) archive builder for `.xlsx`.
fn build_store_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central_dir = Vec::new();

    for &(name, data) in entries {
        let name_bytes = name.as_bytes();
        let crc = crc32_ieee(data);
        let size = data.len() as u32;
        let local_offset = out.len() as u32;

        // Local file header
        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
        out.extend_from_slice(&0u16.to_le_bytes()); // STORE
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory header
        central_dir.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        central_dir.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central_dir.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central_dir.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // STORE
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // mod time
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // mod date
        central_dir.extend_from_slice(&crc.to_le_bytes());
        central_dir.extend_from_slice(&size.to_le_bytes());
        central_dir.extend_from_slice(&size.to_le_bytes());
        central_dir.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central_dir.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central_dir.extend_from_slice(&local_offset.to_le_bytes());
        central_dir.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = central_dir.len() as u32;
    out.extend_from_slice(&central_dir);

    // End of central directory record
    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // zip comment len
    out
}
