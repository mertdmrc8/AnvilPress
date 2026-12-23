# AnvilPress v1.1.0

**AnvilPress**, Anvil ekosisteminin (`Anvil Forge`, `AnvilGrid`, `AnvilWrite`) saf Native Rust (`eframe`/`egui`/`glow` + `hayro` + `lopdf`) yerel PDF görüntüleyici, düzenleyici ve dönüştürücü uygulamasıdır.

## Öne Çıkan Özellikler
- **Sayfa İşlemleri:** Boş sayfa ekleme, araya PDF ekleme, çoklu PDF birleştirme, sayfa silme, döndürme (`±90°`, `180°`), etkileşimli kırpma (CropBox), sürükle-bırak sayfa sıralama, sayfa aralığı çıkarma ve çoklu PDF bölme (`.zip`).
- **Düzenleme & İşaretleme:** Metin kutusu ekleme, mevcut yazıyı düzenleme, sürükle-boyutlandır görsel ekleme, çizimle imza (serbest el imza tuvali), sayfa notu (sticky note), vurgulama (highlight) ve kalıcı karartma (redaction).
- **Belge Araçları:** Türkçe duyarlı tam metin arama (`Ctrl+F`), Windows 10/11 yerleşik Türkçe+İngilizce OCR (aranabilir metin katmanı), PDF sıkıştırma (Yüksek/Orta/Düşük), 15 adımlı Geri Al/Yinele (`Ctrl+Z`/`Ctrl+Y`), Favori araçlar, Canlı Baskı Önizlemeli Yazdır (`Ctrl+P`).
- **Dosya Dönüştürücü (Convert):** `PDF → DOCX`, `PDF → TXT`, `PDF → PNG (.zip)`, `PDF → JPEG (.zip)`, `PNG/JPEG → PDF`.
- **Birleşik Anvil Deneyimi:** Çerçevesiz 36px Fluent başlık çubuğu (`− □/❐ ×`), `Ctrl+Fare Tekerleği` ±%10 hassas yakınlaştırma, 5 ortak tema (`Koyu`, `Koyu Gri`, `Renkli`, `Beyaz`, `Gece Mavisi`) + **Anvil Forge** otomatik tema eşitleme, CDN önbelleksiz GitHub Releases otomatik güncelleyici.

## Derleme ve Test
```powershell
cargo test
cargo build --release
```
