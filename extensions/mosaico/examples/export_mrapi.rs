fn main() {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| String::from("mosaico.mrapi"));
    mirui::api::write_description_file::<mirui_mosaico::MosaicoApi>(&path)
        .expect("write mosaico.mrapi");
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    println!("Wrote {path} ({size} B)");
}
