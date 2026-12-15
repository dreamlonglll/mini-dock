//! 把 Windows 清单嵌进 exe。gpui-kit 开了 `gpui-fast` 之后由应用自己提供清单；没有它，高分屏的缩放
//! 会由系统代劳而发糊，新版通用控件也用不了。测试程序同样需要，所以对所有目标生效。

fn main() {
    let manifest = std::path::absolute("resources/mini-dock.manifest.xml").unwrap();
    println!("cargo:rerun-if-changed=resources/mini-dock.manifest.xml");
    println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", manifest.display());
}
