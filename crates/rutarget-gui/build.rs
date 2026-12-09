//! 把应用图标嵌入可执行文件（资源 ID 1，rgpui Windows 窗口默认加载它）。

fn main() {
    embed_resource::compile("assets/app.rc", embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}
