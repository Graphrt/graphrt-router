//! The commit this binary was built from (see build.rs).

/// The short commit sha, or `unknown` for a build outside the image build.
pub const GIT_SHA: &str = env!("GRAPHRT_BUILD_SHA");

/// `graphrt-build-sha=<sha>;` as one string in the binary, for the check of an image.
pub const MARKER: &str = env!("GRAPHRT_BUILD_MARKER");

/// What `--version` prints; it also keeps the marker in the binary.
pub fn version_line() -> String {
    format!("graphrt-router {GIT_SHA} ({MARKER})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marker_names_the_sha() {
        assert_eq!(MARKER, format!("graphrt-build-sha={GIT_SHA};"));
        assert!(version_line().contains(MARKER));
    }
}
