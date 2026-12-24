//! Netscape bookmarks.html exporter — importable by every browser.
//! One folder per source; tags ride in the (de-facto) `TAGS` attribute.

use std::io::Write;

use crate::errors::DbsError;
use crate::storage::ExportQuery;

use super::list::{escape, links_by_source};
use super::{ExportResult, ExportSource, Exporter};

pub struct BookmarksExporter;

impl Exporter for BookmarksExporter {
    fn format(&self) -> &'static str {
        "bookmarks"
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
        let mut s = String::from(
            "<!DOCTYPE NETSCAPE-Bookmark-file-1>\n\
             <META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">\n\
             <TITLE>Bookmarks</TITLE>\n<H1>Bookmarks</H1>\n<DL><p>\n",
        );
        let mut count = 0u64;
        for (name, links) in links_by_source(source) {
            s.push_str(&format!("  <DT><H3>{}</H3>\n  <DL><p>\n", escape(&name)));
            for l in &links {
                let date = l
                    .added
                    .map(|d| format!(" ADD_DATE=\"{d}\""))
                    .unwrap_or_default();
                let tags = if l.tags.is_empty() {
                    String::new()
                } else {
                    format!(" TAGS=\"{}\"", escape(&l.tags.join(",")))
                };
                s.push_str(&format!(
                    "    <DT><A HREF=\"{}\"{date}{tags}>{}</A>\n",
                    escape(&l.url),
                    escape(&l.title)
                ));
                count += 1;
            }
            s.push_str("  </DL><p>\n");
        }
        s.push_str("</DL><p>\n");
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
    fn round_trips_urls_tags_and_dates_and_skips_tombstones() {
        let src = TestSource(vec![
            test_row(
                "raindrop",
                "A <b> & \"q\"",
                "https://x.test/?a=1&b=2",
                false,
            ),
            test_row("raindrop", "gone", "https://gone.test/", true),
            test_row("raindrop", "evil", " JaVa\tscript:alert(1)", false),
        ]);
        let mut out = Vec::new();
        let r = BookmarksExporter
            .write(&src, &mut out, &ExportQuery::default())
            .unwrap();
        let doc = String::from_utf8(out).unwrap();
        assert_eq!(r.item_count, 1);
        assert!(doc.starts_with("<!DOCTYPE NETSCAPE-Bookmark-file-1>"));
        assert_eq!(attr_values(&doc, "HREF"), vec!["https://x.test/?a=1&b=2"]);
        assert_eq!(attr_values(&doc, "TAGS"), vec!["a,b&c"]);
        assert_eq!(attr_values(&doc, "ADD_DATE"), vec!["1767323045"]);
        assert!(doc.contains("A &lt;b&gt; &amp; &quot;q&quot;"));
        assert!(!doc.contains("gone.test"));
        assert!(!doc.to_lowercase().contains("script:"));
    }
}
