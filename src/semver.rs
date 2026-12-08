//! Comparing semantic versions, for detecting an installed update.

#![cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]

fn parse_semver(value: &str) -> Option<(Vec<u64>, Option<&str>)> {
    let without_build = value.trim().split('+').next()?;
    let (core, pre) = match without_build.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (without_build, None),
    };
    let mut parts: Vec<u64> = core
        .split('.')
        .map(|part| part.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    if parts.is_empty() {
        return None;
    }
    while parts.len() > 1 && parts.last() == Some(&0) {
        parts.pop();
    }
    Some((parts, pre))
}

/// Whether `candidate` is a later version than `current`; unreadable
/// versions are never newer.
pub fn newer(candidate: &str, current: &str) -> bool {
    let (Some((cand_core, cand_pre)), Some((curr_core, curr_pre))) =
        (parse_semver(candidate), parse_semver(current))
    else {
        return false;
    };
    match cand_core.cmp(&curr_core) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => match (cand_pre, curr_pre) {
            (None, Some(_)) => true,
            (Some(_), None) | (None, None) => false,
            (Some(a), Some(b)) => a > b,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_versions_compare_component_wise() {
        assert!(newer("3.2.0", "3.1.3"));
        assert!(newer("3.1.4", "3.1.3"));
        assert!(!newer("3.1.3", "3.1.3"));
        assert!(!newer("3.1.2", "3.1.3"));
        assert!(!newer("2.9.9", "3.1.3"));
        assert!(newer("4.0", "3.1.3"));
        assert!(!newer("4.0.0", "4.0"));
        assert!(!newer("4.0", "4.0.0"));
        assert!(newer("4.0.0", "4.0.0-rc.1"));
        assert!(!newer("4.0.0-rc.1", "4.0.0"));
        assert!(newer("4.0.1-rc.1", "4.0.0"));
    }
}
