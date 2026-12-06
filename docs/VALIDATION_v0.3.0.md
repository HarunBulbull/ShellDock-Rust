# Windows v0.3.0 doğrulaması

- TypeScript/Vite üretim derlemesi (`tsc -b && vite build`), 12 Rust testi (`cargo test`), 18 Chromium/Playwright arayüz testi, `cargo fmt` ve `cargo clippy --all-targets -- -D warnings` geçti.
- Loopback SSH/SFTP fixture’ına hata enjeksiyonu eklendi: `/__drop_once.bin` okunurken ve `/dropzone/` altına yazılırken 1 MiB’den sonra TCP bağlantısı bir kez sert biçimde kesilir. Rust testi her iki yönde de motorun `reconnecting` durumunu raporladığını, yeniden bağlandığını ve dosyanın bayt bayt doğru tamamlandığını (yüklemede içerik doğrulamasıyla) denetler.
- Aynı test `different` politikasının boyutu eşleşen dosyayı atladığını, Windows’ta geçersiz uzak adın yalnızca o dosyayı başarısız saydığını ve diğer dosyaların indirildiğini, 2.200+ öğeli ağacın 4 paralel bağlantıyla indirildiğini doğrular. Önceki testler (iptal temizliği, rollback, bozuk sunucu verisi tespiti, host anahtarı değişikliği) korunur.
- Playwright testleri: indirmenin yalnızca “file sizes verified” yazdığı, Explorer klasörüne bırakmanın uygulama içi indirme kuyruğuna (doğru hedefle) düştüğü, kopan bağlantının aynı oturum kimliğiyle otomatik yeniden bağlandığı (bir başarısız denemeden sonra) ve başarısız işin kuyruğu silmeden `different` politikasıyla yeniden denenebildiği.

## Test sınırları

- Explorer/Masaüstü hedef çözümlemesi (`IShellWindows`, `IFolderView`, UI Automation) derlenir ve çalışma zamanında yalnızca bırakma anında devreye girer; canlı masaüstünde fiziksel fareyle elle denenmelidir.
- Gerçek ağ kesintisi (Wi-Fi kapatma, uyku/uyanma) ve üretim OpenSSH sunucuları ayrıca denenmelidir; fixture kesintisi TCP soketini sunucu tarafında yok ederek bunu taklit eder.
- `scripts/smoke-files.cjs` yeni durum metinlerine göre güncellendi; yalıtılmış kimlikle derlenmiş bir yürütülebilir dosya gerektirir.
