//! CSV rows for command output.

/// Appends one row with its line end; fields are quoted when they need it.
pub(crate) fn row(out: &mut Vec<u8>, fields: &[&str]) {
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        if f.contains([',', '"', '\n', '\r']) {
            out.push(b'"');
            out.extend_from_slice(f.replace('"', "\"\"").as_bytes());
            out.push(b'"');
        } else {
            out.extend_from_slice(f.as_bytes());
        }
    }
    out.push(b'\n');
}

#[cfg(test)]
mod tests {
    #[test]
    fn quoting() {
        let mut v = Vec::new();
        super::row(&mut v, &["a", "b,c", "d\"e", ""]);
        assert_eq!(v, b"a,\"b,c\",\"d\"\"e\",\n");
    }
}
