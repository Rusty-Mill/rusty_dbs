//! OPML 2.0 exporter: one outline per source, `type="link"` children.

use std::io::Write;

use crate::errors::DbsError;
use crate::storage::ExportQuery;

use super::list::{escape, links_by_source};
use super::{ExportResult, ExportSource, Exporter};

pub struct OpmlExporter;

impl Exporter for OpmlExporter {
    fn format(&self) -> &'static str {
        "opml"
    }
    fn media_type(&self) -> &'static str {
        "text/x-opml"
    }
    fn file_ext(&self) -> &'static str {
        ".opml"
    }

    fn write(
        &self,
        source: &dyn ExportSource,
        out: &mut dyn Write,
        _query: &ExportQuery,
    ) -> Result<ExportResult, DbsError> {
        let mut s = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<opml version=\"2.0\">\n\
             <head><title>dbs export</title></head>\n<body>\n",
        );
        let mut count = 0u64;
        for (name, links) in links_by_source(source) {
            s.push_str(&format!("  <outline text=\"{}\">\n", escape(&name)));
            for l in &links {
                let cat = if l.tags.is_empty() {
                    String::new()
                } else {
                    format!(" category=\"{}\"", escape(&l.tags.join(",")))
                };
                s.push_str(&format!(
                    "    <outline type=\"link\" text=\"{}\" url=\"{}\"{cat}/>\n",
                    escape(&l.title),
                    escape(&l.url)
                ));
                count += 1;
            }
            s.push_str("  </outline>\n");
        }
        s.push_str("</body>\n</opml>\n");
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
    fn round_trips_links_and_skips_tombstones_and_urlless_rows() {
        let mut no_url = test_row("s", "t", "", false);
        no_url.remove("url");
        let src = TestSource(vec![
            test_row("s", "T & \"1\"", "https://a.test/?x=1&y=2", false),
            test_row("s", "dead", "https://dead.test/", true),
            no_url,
        ]);
        let mut out = Vec::new();
        let r = OpmlExporter
            .write(&src, &mut out, &ExportQuery::default())
            .unwrap();
        let doc = String::from_utf8(out).unwrap();
        assert_eq!(r.item_count, 1);
        assert_eq!(attr_values(&doc, "url"), vec!["https://a.test/?x=1&y=2"]);
        assert_eq!(attr_values(&doc, "text"), vec!["s", "T & \"1\""]);
        assert_eq!(attr_values(&doc, "category"), vec!["a,b&c"]);
    }
}
