# macOS → Windows özellik eşitliği

Kaynak incelemesi: `HarunBulbull/ShellDock`, bu çalışma sırasında `.reference/ShellDock` altında salt referans kopyası. Bu klasör Git'e dahil edilmez.

İncelenen kaynak commit: `acce1c24e8c88d858f2efb3942487e9846eff856`.

**Kodlandı** ifadesi her iş akışının uçtan uca doğrulandığı anlamına gelmez. v0.3.0’da 12 Rust ve 18 arayüz testi geçti; aşağıda doğrulanan ve bekleyen işler ayrıdır.

| Kaynak işlev                              | Windows durumu                                                                                                             | Sonraki doğrulama / iş                         |
| ----------------------------------------- | -------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------- |
| Sunucu CRUD, grup, arama, favori          | Kodlandı                                                                                                                   | Kalıcılığı masaüstünde dene                    |
| Parola / private key                      | Loopback testi geçti; şifreli RSA ve Ed25519 dahil                                                                         | OpenSSH üretim benzeri sunucularda dene        |
| SSH agent                                 | Kodlandı                                                                                                                   | Windows OpenSSH agent uyumluluğu               |
| Host anahtarı güven kararı                | UI ve değişen anahtar Rust testi geçti                                                                                     | Gerçek sunucu anahtarı değişimi senaryosu      |
| Keychain karşılığı                        | Windows Credential Manager yazma/okuma/silme testi geçti                                                                   | Uygulama UI'sinden credential yaşam döngüsü    |
| Çoklu SSH sekmeleri                       | Kodlandı, UI testi geçti                                                                                                   | Çoklu gerçek sunucu testi                      |
| Çoklu pencere / sekme ayırma              | Planlandı                                                                                                                  | Tauri pencere ve oturum sahipliği              |
| Terminal araması                          | Kodlandı                                                                                                                   | Unicode ve uzun scrollback                     |
| Terminal tema / yazı / sağ tık tercihleri | Yazı boyutu ve sağ tık menüsü; v0.3.0 Ayarlar: yeniden bağlanma, keepalive, zaman aşımı, paralel transfer                  | Tema seçimi                                    |
| SFTP gezinme                              | v0.2.2: `PooledSftp` havuzu ve özyinelemeli toplu silme eklendi                                                            | Büyük dizin ve bağlantı kesintisi              |
| Klasör oluştur / yeniden adlandır / sil   | v0.2.2: yeni dosya, çoklu toplu silme ve `chmod` eklendi                                                                   | Yetki kenar durumları                          |
| Uzak metin düzenleme                      | v0.2.2: CodeMirror 6 sekmeli/split editör, `.part` kayıt, `mtime` çakışma kontrolü, harici izleyici                        | Harici uygulama otomasyonu                     |
| Dosya yükle / indir                       | v0.3.0: 4 paralel bağlantı; kopmada yeniden bağlanıp kaldığı bayttan devam (loopback kesinti testi geçti)                  | Gerçek ağ kesintisi, disk doluluğu             |
| Dosya ilerlemesi                          | v0.3.0: iş başına byte, hız, kalan süre, geçerli dosya ve dosya bazlı hata listesi                                         | Çok büyük dosyalarda profil çıkarma            |
| Dosya / klasör çoğaltma                   | v0.2.2: `duplicate` ve yerel `copy` eklendi                                                                                | Uzaktan büyüğe çoğaltma                        |
| Klasör transfer / merge / conflict policy | v0.2.0: iç içe ve boş klasörler, Skip/Replace, staging ve rollback test edildi                                             | Büyük ağaçlar ve kesintiler                    |
| Kuyruk / pause / resume / cancel / retry  | v0.3.0: iş listesi, duraklat / sürdür / yeniden dene / iptal; başarısız iş kuyruğu silmez                                  | Uygulama kapanınca kalıcı kuyruk               |
| Yerel + uzak çift panel                   | v0.2.2: sürücü/kısayol seçici, sütun sıralama, Geri/İleri ve sağ tık menüleri                                              | Ek tercih kalıcılığı                           |
| Explorer sürükle-bırak                    | v0.3.0: Explorer klasörü / Masaüstü hedefi çözülür, indirme uygulama içi ilerlemeyle yapılır; diğer hedeflerde sanal dosya | Fiziksel fareyle canlı masaüstü denemesi       |
| SFTP keepalive / otomatik reconnect       | v0.3.0: SSH ve SFTP keepalive, geri çekilmeli otomatik yeniden bağlanma, kabuktan bağımsız oturum kimliği                  | Uyku/uyanma ve Wi-Fi değişimi denemesi         |
| Uzak recursive search / favori yollar     | Planlandı                                                                                                                  | Bütçeli tarama ve yol deposu                   |
| Karşılaştırma / senkronizasyon            | Planlandı                                                                                                                  | Önizlemeli, açık onaylı senkronizasyon planı   |
| SHA-256 dosya doğrulama                   | v0.3.0: uzak/yerel akışlı SHA-256 kopyalama ve karşılaştırma                                                               | —                                              |
| Sunucular arası kopya                     | Planlandı                                                                                                                  | Kota ve temizlik kontrollü geçici staging      |
| Finder Services / Dock karşılığı          | Planlandı                                                                                                                  | Explorer bağlam menüsü / dosya açma ilişkileri |
| Anonim tanı raporu                        | Planlandı                                                                                                                  | Kimlik, yol, çıktı, sır içermeyen rapor        |
| Oturum restorasyonu                       | v0.3.0: kayıtlı sunucu sekmeleri açılışta bağlantısız geri yüklenir                                                        | Sürümlemeli workspace şeması                   |

Öncelik: büyük dosya/kesinti testleri → kalıcı kuyruk ve devam → senkronizasyon → dışa sürükleme ve Explorer bağlam menüsü entegrasyonu. Yerel/uzak çift panel ve ilk toplu klasör transferi akışı tamamlandı.

Yerel dosya silme/yeniden adlandırma, Delete/F2 ve harfle seçim v0.2.1’de eklendi. Yerel sürükleme pointer hareketleriyle test edilir. Üzerine yazma sonrası indirilen içerik yeniden karşılaştırılır; yanlış veri döndüren fixture sunucusu başarı yerine hata üretir.
