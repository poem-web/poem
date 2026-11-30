use poem::Route;

fn normalize_path(path: &str) -> String {
    if path.is_empty() {
        "/".to_string()
    } else if !path.starts_with('/') {
        format!("/{path}")
    } else {
        path.to_string()
    }
}

#[doc(hidden)]
pub fn join_path(base: &str, path: &str) -> String {
    let base = normalize_path(base);
    let path = normalize_path(path);

    if path == "/" {
        return base;
    }

    if base.ends_with('/') {
        base + path.trim_start_matches('/')
    } else {
        base + &path
    }
}

#[doc(hidden)]
pub struct ParameterBinding {
    pub name: &'static str,
    pub suffix_capture: Option<&'static str>,
    pub is_path: bool,
}

#[doc(hidden)]
pub fn resolve_parameter_names<const N: usize>(
    bindings: [ParameterBinding; N],
    positional_names: &[&'static str],
    prefix: &str,
) -> [&'static str; N] {
    let prefix_captures = Route::path_parameter_names(prefix).collect::<Vec<_>>();
    // Resolve named captures before assigning the remaining ones by position.
    let named_captures = bindings.each_ref().map(|binding| {
        if binding.is_path {
            binding.suffix_capture.or_else(|| {
                prefix_captures
                    .contains(&binding.name)
                    .then_some(binding.name)
            })
        } else {
            None
        }
    });
    let mut positional = positional_names
        .iter()
        .copied()
        .filter(|name| !named_captures.contains(&Some(*name)));

    std::array::from_fn(|index| {
        let binding = &bindings[index];
        if binding.is_path {
            named_captures[index]
                .or_else(|| positional.next())
                .unwrap_or(binding.name)
        } else {
            binding.name
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_join_path() {
        assert_eq!(join_path("", "/abc"), "/abc");
        assert_eq!(join_path("/abc", "/def"), "/abc/def");
        assert_eq!(join_path("/abc", "def"), "/abc/def");
        assert_eq!(join_path("abc/def", "ghi"), "/abc/def/ghi");
        assert_eq!(join_path("/", "/ghi"), "/ghi");
        assert_eq!(join_path("/", "/"), "/");
        assert_eq!(join_path("/abc", ""), "/abc");
        assert_eq!(join_path("", ""), "/");
        assert_eq!(join_path("/abc/", "/"), "/abc/");
        assert_eq!(join_path("/abc/", "/def"), "/abc/def");
        assert_eq!(join_path("/abc/", "/def/"), "/abc/def/");
    }
}
