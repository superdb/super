//! A file's format from its name (Go's `sio.FormatFromPath` and
//! `anyio.ReadFormatFromPath`).

/// Go's `sio.FormatFromPath`: the format a file extension names, or ""
/// for none.
pub fn format_from_extension(path: &str) -> &'static str {
    // Go's filepath.Ext: the suffix from the final '.' in the final
    // path element.
    let base = path.rsplit('/').next().unwrap_or(path);
    let ext = base.rfind('.').map_or("", |i| &base[i..]);
    match ext {
        ".arrows" => "arrows",
        ".bsup" => "bsup",
        ".csv" => "csv",
        ".json" | ".jsonl" | ".ndjson" => "json",
        ".parquet" => "parquet",
        ".sup" => "sup",
        ".text" | ".txt" => "line",
        ".tsv" => "tsv",
        _ => "",
    }
}

/// Go's `anyio.ReadFormatFromPath`: the format to read `path` as when no
/// format is given, from its extension (ignoring a final `.gz`).  An
/// HTTP, HTTPS or S3 object without one, or standard input, is "auto"
/// (detected), and any other path is "", which leaves the choice to the
/// caller's default.
pub fn read_format_from_path(path: &str) -> &'static str {
    let scheme = path.split_once(':').map(|(s, _)| s);
    if let Some("http" | "https" | "s3") = scheme {
        // Go looks at the URL's path, so a query string doesn't hide
        // the extension.
        let rest = &path[path.find(':').unwrap() + 1..];
        let end = rest.find(['?', '#']).unwrap_or(rest.len());
        let f = format_from_extension(strip_gz(&rest[..end]));
        return if f.is_empty() { "auto" } else { f };
    }
    let f = format_from_extension(strip_gz(path));
    if !f.is_empty() {
        return f;
    }
    match path {
        "/dev/fd/0" | "/dev/stdin" | "stdio:stdin" => "auto",
        _ => "",
    }
}

fn strip_gz(path: &str) -> &str {
    path.strip_suffix(".gz").unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(read_format_from_path("a/b.csv"), "csv");
        assert_eq!(read_format_from_path("b.json.gz"), "json");
        assert_eq!(read_format_from_path("x.ndjson"), "json");
        assert_eq!(read_format_from_path("dir.sup/file"), "");
        assert_eq!(read_format_from_path("file"), "");
        assert_eq!(read_format_from_path("stdio:stdin"), "auto");
        assert_eq!(read_format_from_path("/dev/stdin"), "auto");
        assert_eq!(read_format_from_path("http://h/api?x=1"), "auto");
        assert_eq!(read_format_from_path("https://h/a.tsv?x=1"), "tsv");
        assert_eq!(read_format_from_path("s3://b/k.parquet"), "parquet");
    }
}
