//! Static HTML exporter: a single self-contained page, one section per
//! source. Only `http(s)` URLs become links (no `javascript:` hrefs).

use std::io::Write;

use crate::errors::DbsError;
use crate::storage::ExportQuery;

use super::list::{escape, links_by_source};
use super::{ExportResult, ExportSource, Exporter};

pub struct HtmlExporter;

const STYLE: &str =
    "body{font:16px/1.5 system-ui,sans-serif;max-width:50rem;margin:2rem auto;padding:0 1rem}\
h2{margin-top:2rem}li{margin:.3rem 0}small{color:#666}";

fn is_web(url: &str) -> bool {
    let u = url.to_ascii_lowercase();
    u.starts_with("http://") || u.starts_with("https://")
}

impl Exporter for HtmlExporter {
    fn format(&self) -> &'static str {
        "html"
    }
    fn media_type(&self) -> &'static str {
        "text/html"
    }
    fn file_ext(&self) -> &'static str {
        ".html"
    }

    fn write(
        &self,
        source: &dyn ExportSource,
        out: &mut dyn Write,
        _query: &ExportQuery,
    ) -> Result<ExportResult, DbsError> {
        let mut s = format!(
            "<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
             <title>dbs export</title><style>{STYLE}</style></head><body>\n<h1>dbs export</h1>\n"
        );
        let mut count = 0u64;
        for (name, links) in links_by_source(source) {
            s.push_str(&format!("<h2>{}</h2>\n<ul>\n", escape(&name)));
            for l in &links {
                let title = escape(&l.title);
                let item = if is_web(&l.url) {
                    format!("<a href=\"{}\">{title}</a>", escape(&l.url))
                } else {
                    format!("{title} <small>{}</small>", escape(&l.url))
                };
                let tags = if l.tags.is_empty() {
                    String::new()
                } else {
                    format!(" <small>[{}]</small>", escape(&l.tags.join(", ")))
                };
                s.push_str(&format!("<li>{item}{tags}</li>\n"));
                count += 1;
            }
            s.push_str("</ul>\n");
        }
        s.push_str("</body></html>\n");
        out.write_all(s.as_bytes())
            .map_err(|e| DbsError::Storage(format!("failed to write export: {e}")))?;
        Ok(ExportResult {
            format: self.format().into(),
            item_count: count,
            bytes_written: s.len() as u64,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::list::{attr_values, test_row, TestSource};
    use super::*;

    #[test]
    fn round_trips_web_links_and_never_emits_script_hrefs() {
        let src = TestSource(vec![
            test_row("s", "<script>x</script>", "https://a.test/?q=1&r=2", false),
            test_row("s", "evil", "javascript:alert(1)", false),
            test_row("s", "dead", "https://dead.test/", true),
        ]);
        let mut out = Vec::new();
        let r = HtmlExporter
            .write(&src, &mut out, &ExportQuery::default())
            .unwrap();
        let doc = String::from_utf8(out).unwrap();
        assert_eq!(r.item_count, 2);
        assert_eq!(attr_values(&doc, "href"), vec!["https://a.test/?q=1&r=2"]);
        assert!(!doc.contains("<script>x"));
        assert!(!doc.contains("dead.test"));
    }
}
