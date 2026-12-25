// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Cross-platform facade for resolving Windows `shell:<Name>` URIs and `knownfolder:{GUID}`
//! references (no-op returning `None` on non-Windows).

use std::path::PathBuf;

/// Resolves a `shell:<Name>` (or `shell:<Name>\subpath`) URI to a local filesystem path on Windows.
#[must_use]
pub fn resolve_shell_uri(input: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        crate::windows::shell_folders::resolve_shell_uri(input)
    }
    #[cfg(not(windows))]
    {
        let _ = input;
        None
    }
}

/// Resolves a `knownfolder:{GUID}` or bare `{GUID}` string to a local filesystem path on Windows.
#[must_use]
pub fn resolve_known_folder_guid(guid_text: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        crate::windows::shell_folders::resolve_known_folder_guid(guid_text)
    }
    #[cfg(not(windows))]
    {
        let _ = guid_text;
        None
    }
}
