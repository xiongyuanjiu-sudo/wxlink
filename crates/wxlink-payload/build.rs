#[path = "../winres_helper.rs"]
mod winres_helper;

fn main() {
    // payload DLL 注入目标进程，VERSIONINFO 不写品牌名与目标宿主描述，降低静态特征面。
    winres_helper::embed_neutral_dll_version_info("wxlink_payload");
}
