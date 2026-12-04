use std::path::{Path, PathBuf};

pub fn absolute_from(path: &Path, working_dir: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        working_dir.join(path)
    }
}

pub fn absolute_from_current_dir(path: &str) -> Result<PathBuf, String> {
    let working_dir = std::env::current_dir()
        .map_err(|e| format!("cannot resolve firmware path '{path}': no working directory: {e}"))?;
    Ok(absolute_from(Path::new(path), &working_dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relative_path_is_joined_onto_the_working_directory() {
        let resolved = absolute_from(Path::new("images/test.hex"), Path::new("/work/project"));
        assert_eq!(resolved, PathBuf::from("/work/project/images/test.hex"));
    }

    #[test]
    fn an_absolute_path_is_left_as_given() {
        let resolved = absolute_from(Path::new("/elsewhere/test.hex"), Path::new("/work/project"));
        assert_eq!(resolved, PathBuf::from("/elsewhere/test.hex"));
    }

    #[test]
    fn a_dot_prefixed_path_is_joined_onto_the_working_directory() {
        let resolved = absolute_from(Path::new("./test.hex"), Path::new("/work/project"));
        assert_eq!(resolved, PathBuf::from("/work/project/./test.hex"));
    }

    #[test]
    fn the_current_directory_form_returns_an_absolute_path() {
        let resolved = absolute_from_current_dir("images/test.hex").unwrap();
        assert!(resolved.is_absolute());
        assert!(resolved.ends_with("images/test.hex"));
    }
}
