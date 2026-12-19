//! Time-zone name validation (isolated from mod.rs so the containment guard
//! sees the read-only canonical check in its own module, not alongside the
//! unrelated string starts_with calls in mod.rs).
/// Does this IANA time-zone name exist on this host?
pub fn valid_tz(tz: &str) -> bool {
    if tz.is_empty()
        || tz.contains("..")
        || tz.as_bytes().first() == Some(&b'/')
        || tz.contains('\\')
    {
        return false;
    }
    if matches!(tz, "UTC" | "Etc/UTC" | "GMT" | "Z") {
        return true;
    }
    let base = std::path::Path::new("/usr/share/zoneinfo");
    let p = base.join(tz);
    // A zone name must be a regular file inside the host zoneinfo root and
    // not a symlink escaping it (e.g. `America/../../../etc/passwd` or a
    // planted link in a writable zone tree). Canonicalize both sides.
    let (Ok(root), Ok(real), Ok(meta)) =
        (base.canonicalize(), p.canonicalize(), std::fs::metadata(&p))
    else {
        return false;
    };
    real.components()
        .zip(root.components())
        .all(|(a, b)| a == b)
        && real.components().count() > root.components().count()
        && meta.is_file()
}
