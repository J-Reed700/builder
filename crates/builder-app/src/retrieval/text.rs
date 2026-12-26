//! Shared workspace scope key and lexical query tokenization for retrieval
//! contexts (code index, research and memory).
use builder_tools::Workspace;
use std::collections::BTreeSet;

/// Canonical string scope key identifying a workspace across retrieval stores.
pub(crate) fn scope(workspace: &Workspace) -> String {
    workspace.root().to_string_lossy().into_owned()
}

pub(crate) const QUERY_STOP_WORDS: &[&str] = &[
    "a", "an", "and", "are", "be", "can", "could", "do", "does", "for", "from", "how", "i", "in",
    "is", "it", "make", "of", "on", "or", "should", "so", "that", "the", "this", "to", "was",
    "what", "when", "where", "which", "with", "would", "you",
];

pub(crate) fn query_terms(query: &str) -> Vec<String> {
    let mut terms = BTreeSet::new();
    for token in
        query.split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
    {
        if (2..=80).contains(&token.len())
            && !QUERY_STOP_WORDS.contains(&token.to_ascii_lowercase().as_str())
        {
            terms.insert(token.to_owned());
            for part in identifier_parts(token) {
                if !QUERY_STOP_WORDS.contains(&part.as_str()) {
                    terms.insert(part);
                }
            }
        }
        if terms.len() >= 16 {
            break;
        }
    }
    terms.into_iter().take(16).collect()
}

pub(crate) fn identifier_parts(identifier: &str) -> Vec<String> {
    let mut parts = Vec::new();
    for section in identifier.split('_') {
        let bytes = section.as_bytes();
        let mut start = 0;
        for index in 1..bytes.len() {
            if bytes[index].is_ascii_uppercase() && bytes[index - 1].is_ascii_lowercase() {
                if index - start >= 2 {
                    parts.push(section[start..index].to_ascii_lowercase());
                }
                start = index;
            }
        }
        if section.len().saturating_sub(start) >= 2 {
            parts.push(section[start..].to_ascii_lowercase());
        }
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_terms_splits_camel_and_snake_and_filters_stop_words() {
        let terms = query_terms("Can you fix shieldDropRate in arena_mode?");
        assert!(terms.contains(&"shieldDropRate".to_owned()));
        assert!(terms.contains(&"shield".to_owned()));
        assert!(terms.contains(&"drop".to_owned()));
        assert!(terms.contains(&"rate".to_owned()));
        assert!(terms.contains(&"arena_mode".to_owned()));
        assert!(terms.contains(&"arena".to_owned()));
        assert!(terms.contains(&"mode".to_owned()));
        assert!(!terms.contains(&"Can".to_owned()));
        assert!(!terms.contains(&"you".to_owned()));
        assert!(!terms.contains(&"in".to_owned()));
    }

    #[test]
    fn query_terms_caps_output_at_sixteen_entries() {
        let terms = query_terms("aa_bb_cc_dd_ee_ff_gg_hh_ii_jj_kk_ll_mm_nn_oo_pp_qq_rr_ss_tt");
        assert_eq!(terms.len(), 16);
    }

    #[test]
    fn scope_matches_workspace_root() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        assert_eq!(
            scope(&workspace),
            workspace.root().to_string_lossy().into_owned()
        );
    }
}
