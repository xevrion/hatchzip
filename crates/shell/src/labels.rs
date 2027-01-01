//! Explorer uses the Windows display language even when the app has its own
//! language override. Keep the registry and COM verbs in the same order.
use crate::{ACTIONS, Action, PACK};

impl Action {
    pub fn localized_label(&self, locale: &str) -> &'static str {
        let locale = locale.to_ascii_lowercase().replace('_', "-");
        let labels = match locale.split('-').next().unwrap_or_default() {
            "ar" => [
                "استخراج الملفات…",
                "استخراج هنا",
                "استخراج هنا (الاحتفاظ بالأرشيف)",
                "استخراج إلى مجلد جديد",
                "اختبار الأرشيف",
                "ضغط باستخدام HatchZip",
            ],
            "es" => [
                "Extraer archivos…",
                "Extraer aquí",
                "Extraer aquí (conservar el archivo comprimido)",
                "Extraer en una carpeta nueva",
                "Probar el archivo comprimido",
                "Comprimir con HatchZip",
            ],
            "hi" => [
                "फ़ाइलें निकालें…",
                "यहाँ निकालें",
                "यहाँ निकालें (आर्काइव रखें)",
                "नए फ़ोल्डर में निकालें",
                "आर्काइव जाँचें",
                "HatchZip से पैक करें",
            ],
            "id" => [
                "Ekstrak berkas…",
                "Ekstrak di sini",
                "Ekstrak di sini (simpan arsip)",
                "Ekstrak ke folder baru",
                "Uji arsip",
                "Kemas dengan HatchZip",
            ],
            "ko" => [
                "파일 압축 풀기…",
                "여기에 압축 풀기",
                "여기에 압축 풀기(압축 파일 유지)",
                "새 폴더에 압축 풀기",
                "압축 파일 테스트",
                "HatchZip으로 압축",
            ],
            "ru" => [
                "Извлечь файлы…",
                "Извлечь здесь",
                "Извлечь здесь (сохранить архив)",
                "Извлечь в новую папку",
                "Проверить архив",
                "Упаковать с помощью HatchZip",
            ],
            "sv" => [
                "Packa upp filer…",
                "Packa upp här",
                "Packa upp här (behåll arkivet)",
                "Packa upp i en ny mapp",
                "Testa arkivet",
                "Packa med HatchZip",
            ],
            "tr" => [
                "Dosyaları çıkar…",
                "Buraya çıkar",
                "Buraya çıkar (arşivi koru)",
                "Yeni bir klasöre çıkar",
                "Arşivi test et",
                "HatchZip ile sıkıştır",
            ],
            "zh" if matches!(locale.as_str(), "zh" | "zh-cn" | "zh-sg")
                || locale.starts_with("zh-hans") =>
            {
                [
                    "解压文件…",
                    "解压到此处",
                    "解压到此处（保留压缩包）",
                    "解压到新文件夹",
                    "测试压缩包",
                    "使用 HatchZip 打包",
                ]
            }
            _ => return self.label,
        };
        ACTIONS
            .iter()
            .chain([&PACK])
            .position(|a| a.id == self.id)
            .and_then(|i| labels.get(i))
            .copied()
            .unwrap_or(self.label)
    }
}

#[test]
fn every_catalog_has_all_verbs() {
    let ids: Vec<_> = ACTIONS.iter().chain([&PACK]).map(|a| a.id).collect();
    assert_eq!(
        ids,
        [
            "extract-files",
            "extract-here",
            "extract-here-keep",
            "extract-to",
            "test",
            "pack"
        ]
    );
    for entry in
        std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../gui/translations")).unwrap()
    {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            for a in ACTIONS.iter().chain([&PACK]) {
                assert_ne!(
                    a.localized_label(&entry.file_name().to_string_lossy()),
                    a.label
                );
                assert_eq!(a.localized_label("en-US"), a.label);
                assert_eq!(a.localized_label("zh-Hant-TW"), a.label);
            }
        }
    }
}
