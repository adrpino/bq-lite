use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use crate::error::BqResult;

use super::json_path::{parse_json_path_uncached, PathSeg};

const MAX_JSON_PATH_CACHE: usize = 128;

thread_local! {
    static STRICT_PATH_CACHE: RefCell<HashMap<String, Arc<[PathSeg]>>> =
        RefCell::new(HashMap::new());
    static LEGACY_PATH_CACHE: RefCell<HashMap<String, Arc<[PathSeg]>>> =
        RefCell::new(HashMap::new());
}

pub(super) fn parse_json_path_cached(
    path: &str,
    legacy_brackets: bool,
) -> BqResult<Arc<[PathSeg]>> {
    let cache = if legacy_brackets {
        &LEGACY_PATH_CACHE
    } else {
        &STRICT_PATH_CACHE
    };
    if let Some(segs) = cache.with(|c| c.borrow().get(path).cloned()) {
        return Ok(segs);
    }
    let parsed: Arc<[PathSeg]> = parse_json_path_uncached(path, legacy_brackets)?.into();
    cache.with(|c| {
        let mut map = c.borrow_mut();
        if map.len() >= MAX_JSON_PATH_CACHE {
            map.clear();
        }
        map.insert(path.to_owned(), Arc::clone(&parsed));
    });
    Ok(parsed)
}
