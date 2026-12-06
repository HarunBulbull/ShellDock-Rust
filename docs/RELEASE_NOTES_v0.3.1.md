# ShellDock for Windows v0.3.1 — terminal ve menü düzeltmeleri

v0.3.0 üzerine kullanıcı geri bildirimi ve ilk kez uçtan uca çalışan masaüstü CI testlerinin bulduğu düzeltmeler.

## Terminal

- **Yapıştırma:** Sağ tık menüsünden “Paste” sonrasında odak terminale döner; yazmaya devam etmek için tekrar tıklamak gerekmez. `Ctrl+V` artık metni yapıştırır (Windows Terminal gibi); önceden kabuğa `^V` gidiyor, bash bir tuş daha bekliyordu. `Ctrl+Shift+V` de çalışmaya devam eder.
- **Yazı satırı ekranın altında kalmıyor:** Terminal satır/sütun sayısı pencere yeniden boyutlanınca, ekran ölçeği değişince (ör. pencere başka monitöre taşınınca) ve yazı tipi hazır olunca yeniden hesaplanır; her bağlantıdan sonra sunucudaki terminal boyutu görünen alanla eşitlenir.

## Arayüz

- **Sağ tık menüleri ekranda kalır:** Ekranın altına veya sağına yakın açılan menüler yukarı/sola açılır, pencereden uzunsa kaydırılabilir. Kenar çubuğu, sekme, terminal ve dosya paneli menülerinin hepsi için geçerlidir.
- **Dar pencereler:** ~1000 px genişlikte dosya yöneticisi, uzak düzenleyici araç çubuğunu (ve “Close file” düğmesini) kapatıyordu. Dosya yöneticisi artık oturum alanına en az 360 px bırakır, araç çubukları taşmaz ve dar alanda etiketler simgeye dönüşür.

## Test ve CI

- “Windows checks” akışındaki masaüstü testleri ilk kez baştan sona geçiyor. GitHub’ın Windows çalıştırıcılarında WebView2, `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS` ortam değişkenini yok sayıyordu; test derlemeleri hata ayıklama portunu artık uygulamanın kendi ayarıyla alır (`scripts/smoke-config.cjs`). Yayımlanan kurulum dosyalarında uzaktan hata ayıklama açık değildir.
- Smoke testleri başarısızlık nedenini herkese açık GitHub notu olarak raporlar; GitHub Actions bileşenleri Node 24 sürümlerine yükseltildi.
- 20 arayüz testi (yeni: dar pencere, ekran kenarındaki menü, menüden yapıştırma ve `Ctrl+V`) ve 12 Rust testi geçti.

Kurulumdan önce açık ShellDock pencerelerini kapatın. Uygulama kod imzalı değildir.
