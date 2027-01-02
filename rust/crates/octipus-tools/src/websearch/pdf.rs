//! Text layer of a public PDF, streamed through Poppler without writing files.
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
const OUTPUT_LIMIT: usize = 1024 * 1024;
const PAGE_LIMIT: &str = "50";

pub(super) async fn extract(bytes: &[u8]) -> Result<String, String> {
    if !bytes.starts_with(b"%PDF-") {
        return Err("The response was labelled PDF but lacks a PDF header".into());
    }
    tokio::time::timeout(Duration::from_secs(15), read(bytes))
        .await
        .map_err(|_| "PDF text extraction timed out".to_string())?
}

async fn read(bytes: &[u8]) -> Result<String, String> {
    let _slot = READERS
        .acquire()
        .await
        .map_err(|_| "PDF reader unavailable")?;
    // Linux servers can impose a hard address-space ceiling before exec.
    #[cfg(target_os = "linux")]
    let mut command = {
        let mut cmd = tokio::process::Command::new("prlimit");
        cmd.args(["--as=536870912", "--cpu=12", "--", "pdftotext"]);
        cmd
    };
    #[cfg(not(target_os = "linux"))]
    let mut command = tokio::process::Command::new("pdftotext");
    let mut child = command
        .args(["-enc", "UTF-8", "-l", PAGE_LIMIT, "-", "-"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(
            |_| "PDF reading requires pdftotext (Poppler) and, on Linux, prlimit (util-linux).",
        )?;
    let mut stdin = child.stdin.take().ok_or("PDF input unavailable")?;
    let stdout = child.stdout.take().ok_or("PDF output unavailable")?;
    let mut text = Vec::new();
    let write = async move {
        stdin.write_all(bytes).await?;
        stdin.shutdown().await
    };
    let read = async {
        stdout
            .take(1 + OUTPUT_LIMIT as u64)
            .read_to_end(&mut text)
            .await?;
        Ok::<(), std::io::Error>(())
    };
    tokio::try_join!(write, read).map_err(|_| "Could not process PDF data")?;
    if text.len() > OUTPUT_LIMIT {
        return Err("PDF text exceeds 1 MiB. Read a smaller document.".into());
    }
    let status = child.wait().await.map_err(|_| "PDF reader unavailable")?;
    if status.code() == Some(127) {
        return Err("PDF reading requires pdftotext on the server (Poppler).".into());
    }
    if !status.success() {
        return Err("Could not read the PDF. It may be encrypted or damaged.".into());
    }
    let text = String::from_utf8_lossy(&text).trim().to_owned();
    if text.is_empty() {
        return Err("No text layer in the first 50 pages. Scanned documents need OCR.".into());
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn malformed_pdf_is_rejected_before_launch() {
        assert!(
            super::extract(b"<html>")
                .await
                .is_err_and(|e| e.contains("header"))
        );
    }
    #[tokio::test]
    #[ignore = "requires Poppler"]
    async fn extracts_text_from_a_small_public_document() {
        let mut pdf = String::from("%PDF-1.4\n");
        let mut offsets = String::from("0000000000 65535 f \n");
        let stream = "BT /F1 12 Tf 25 50 Td (Octipus article) Tj ET";
        for (i,obj) in [
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>",
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
            &format!("<< /Length {} >>\nstream\n{stream}\nendstream",stream.len())
        ].iter().enumerate(){
            use std::fmt::Write as _;
            let _=writeln!(offsets,"{:010} 00000 n ",pdf.len());
            let _=writeln!(pdf,"{} 0 obj\n{obj}\nendobj",i+1);
        }
        let xref = pdf.len();
        let data = format!(
            "{pdf}xref\n0 6\n{offsets}trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
        );
        assert_eq!(
            super::extract(data.as_bytes()).await,
            Ok("Octipus article".to_string())
        );
    }
}
