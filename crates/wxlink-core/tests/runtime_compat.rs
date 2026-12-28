use wxlink_core::{runtime::RuntimePaths, WxError};

#[test]
fn old_and_new_paths_share_one_selection() {
    let root = std::env::temp_dir().join(format!("wxlink-compat-{}", std::process::id()));
    let selected: Result<RuntimePaths, WxError> = RuntimePaths::resolve(Some(&root));
    let paths = selected.unwrap();
    std::fs::create_dir_all(paths.data_dir()).unwrap();
    std::fs::create_dir(root.join("config")).unwrap();
    std::fs::write(paths.bot_config(), "# synthetic").unwrap();
    let old: Result<&'static RuntimePaths, WxError> = paths.activate();
    let old = old.unwrap();
    let active = wxlink_paths::RuntimePaths::active().unwrap();
    assert_eq!(active.root, old.root);
    assert_eq!(active.rate_limit(), old.rate_limit());
    assert!(std::ptr::eq(old, RuntimePaths::active().unwrap()));
    assert!(matches!(
        RuntimePaths::resolve(Some(&root)).unwrap().activate(),
        Err(WxError::Other(_))
    ));
    std::fs::remove_dir_all(root).unwrap();
}
