#[path = "src/brand_icon.rs"]
mod brand_icon;
#[path = "../winres_helper.rs"]
mod winres_helper;

fn main() {
    println!("cargo:rerun-if-changed=src/brand_icon.rs");

    // 编译期把顶栏同源的品牌 Logo 渲成多尺寸 ICO，嵌进 exe 供 Explorer / 任务栏 / 托盘原生加载。
    let ico_path = std::env::var_os("OUT_DIR")
        .map(std::path::PathBuf::from)
        .map(|dir| dir.join("wxlink-gui.ico"));
    if let Some(path) = &ico_path {
        let bytes = brand_icon::build_ico(&[16, 20, 24, 32, 40, 48, 64, 128, 256]);
        std::fs::write(path, bytes).expect("写入 wxlink-gui.ico 失败");
    }

    winres_helper::embed_targets_with_icon(
        &[winres_helper::WinResTarget {
            bin_name: "wxlink-gui",
            original_filename: "wxlink-gui.exe",
            description: "wxlink 桌面控制台",
            is_dll: false,
        }],
        ico_path.as_deref(),
    );
}
