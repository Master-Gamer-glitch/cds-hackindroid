//! The activity's launch logic, kept free of JNI so it is testable on the host.
//!
//! The activity has no UI: it starts the service, asks for POST_NOTIFICATIONS once, hands a
//! `cds://pair?...` link to the core, and finishes.

/// Whether `uri` is a `cds://pair` link (scheme and host compared case-insensitively, as
/// Android's intent filter does).
pub fn is_pair_uri(uri: &str) -> bool {
    const PREFIX: &str = "cds://pair";
    let Some(head) = uri.get(..PREFIX.len()) else { return false };
    head.eq_ignore_ascii_case(PREFIX)
        && matches!(uri.as_bytes().get(PREFIX.len()), None | Some(b'?' | b'/' | b'#'))
}

/// Tracks the POST_NOTIFICATIONS request.
///
/// NativeActivity doesn't forward `onRequestPermissionsResult`, so the activity re-checks the
/// permission when it comes back after the system dialog: the dialog pauses the activity (or at
/// least takes its window focus) and resumes it (or gives focus back) when it closes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PermissionFlow {
    /// Nothing asked yet.
    #[default]
    Idle,
    /// Asked; `left` once the dialog took over the screen.
    Asked { left: bool },
    /// Answered (or never needed); the activity is finishing.
    Done,
}

impl PermissionFlow {
    pub fn asked(&mut self) {
        *self = PermissionFlow::Asked { left: false };
    }

    pub fn done(&mut self) {
        *self = PermissionFlow::Done;
    }

    /// The activity paused or lost window focus.
    pub fn on_leave(&mut self) {
        if let PermissionFlow::Asked { left } = self {
            *left = true;
        }
    }

    /// The activity resumed or regained window focus. Returns true when the dialog has closed:
    /// time to check the permission and finish. Only true once.
    pub fn on_return(&mut self) -> bool {
        if *self == (PermissionFlow::Asked { left: true }) {
            *self = PermissionFlow::Done;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_uris() {
        assert!(is_pair_uri("cds://pair?v=1&k=abc"));
        assert!(is_pair_uri("CDS://Pair?x"));
        assert!(is_pair_uri("cds://pair"));
        assert!(is_pair_uri("cds://pair/?x"));
        assert!(!is_pair_uri("cds://pairing?x"));
        assert!(!is_pair_uri("cds://other?x"));
        assert!(!is_pair_uri("https://pair"));
        assert!(!is_pair_uri("cds:/"));
        assert!(!is_pair_uri("cds://paiř"));
    }

    #[test]
    fn finishes_after_the_dialog_closes() {
        let mut f = PermissionFlow::default();
        f.asked();
        // The first resume and focus come before the dialog shows: ignore them.
        assert!(!f.on_return());
        f.on_leave();
        assert!(f.on_return());
        // Resume and focus both arrive; only the first one acts.
        assert!(!f.on_return());
        assert_eq!(f, PermissionFlow::Done);
    }

    #[test]
    fn never_asked_never_acts() {
        let mut f = PermissionFlow::default();
        f.on_leave();
        assert!(!f.on_return());
        f.done();
        f.on_leave();
        assert!(!f.on_return());
    }
}
