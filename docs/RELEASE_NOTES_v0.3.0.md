# ShellDock for Windows v0.3.0 — kesintisiz bağlantı, devam eden transferler ve görünür Explorer indirmeleri

Bu sürüm, macOS ShellDock kaynağıyla yeniden karşılaştırılarak bağlantı ve transfer güvenilirliğine odaklanır.

## Bağlantı

- **Otomatik yeniden bağlanma:** Bağlantı koptuğunda (ağ değişimi, uyku, sunucu yeniden başlatma) terminal 1, 2, 4, 8, 15, 30, 60… saniyelik aralıklarla (toplam ~5 dk) yeniden bağlanır; geri sayım ile “Reconnect now” ve “Stop retrying” düğmeleri gösterilir. Windows ağ geri geldiğinde (`online`) deneme hemen yapılır. Kimlik doğrulama hatası ya da değişen host anahtarı gibi kullanıcı kararı gerektiren durumlarda deneme durur. Ayarlardan kapatılabilir.
- **Yeniden bağlan düğmesi düzeltildi:** Oturum kimliği artık kabuktan bağımsızdır. Kabuk düşse bile çalışma alanı Rust tarafında yaşamaya devam eder; yeniden bağlanma aynı kimliğe yeni kabuk bağlar. Dosya paneli klasörünü korur, devam eden transferler iptal edilmez.
- **Terminal donması giderildi:** libssh2, non-blocking modda yarım gönderilmiş keepalive paketinden sonra tüm kanal yazmalarını `EAGAIN` ile reddediyordu. Keepalive artık bekleyen yazma yokken bloklayan modda gönderilir; yanıt vermeyen hat zaman aşımıyla tespit edilip yeniden bağlanmayı tetikler.
- **Ölü bağlantı tespiti:** TCP keepalive (20 sn + 5 sn aralık) ve `TCP_NODELAY` etkin. Boşta duran havuzlanmış SFTP bağlantılarına 10 saniyede bir SSH keepalive gönderilir; ölü bağlantı atılır ve sonraki işlem beklemeden yeniden bağlanır.
- Sekme noktaları bağlı / yeniden bağlanıyor / koptu durumunu gösterir; durum çubuğu yeniden bağlanan oturumları sayar.
- libssh2 hata kodları anlaşılır iletilere çevrilir (kimlik doğrulama, zaman aşımı, bağlantı reddi, anahtar dosyası).

## Transferler

- **Kopmaya dayanıklı motor:** Transfer sırasında bağlantı koparsa motor yeniden bağlanır ve dosyaya **kaldığı bayttan** devam eder (indirme: yerel `.part` sonuna; yükleme: sunucudaki `.part` boyutundan). Durum “Connection lost — reconnecting (attempt 2 of 9)” olarak gösterilir; sunucu yeniden başlatmalarını karşılamak için denemeler yaklaşık 3,5 dakika sürer.
- **Paralel aktarım:** Varsayılan 4 SFTP bağlantısı (Ayarlar: 1–8). Çok sayıda küçük dosyalı klasörler belirgin biçimde hızlanır. 1 MiB okuma/yazma blokları libssh2 boru hattını doldurur.
- **Gerçek doğrulama:** Her indirme ve yükleme sunucudaki boyutla karşılaştırılır; kısa okuma tekrar denenir, sessizce kesik dosya kaydedilmez. Bayt bayt yükleme doğrulaması isteğe bağlıdır. Eski sürümdeki “Transfer complete — verified” yazısı indirmelerde hiç doğrulama yapılmadığı hâlde görünüyordu; artık yalnızca yapılan kontrol yazılır (“file sizes verified” / “every byte verified on the server”).
- **Tek dosya hatası tüm işi durdurmaz:** İzin hatası gibi dosya düzeyindeki sorunlar kaydedilir, diğer dosyalar devam eder; sonuçta açılabilir sorun listesi gösterilir. Windows’ta kaydedilemeyen uzak adlar (`a:b.txt`, `CON` …) planlamayı durdurmaz.
- **İş listesi:** Her transfer ayrı satırda; ilerleme, hız, kalan süre, geçerli dosya. **Duraklat / Sürdür / Yeniden dene / İptal / Listeden kaldır.** Başarısız iş kuyruğu artık silinmez; yeniden deneme tamamlanan dosyaları boyutla atlar.
- Yeni çakışma politikası: **Replace only if the size differs**.
- Uzak/yerel dosya değişiklik zamanları korunur.

## Explorer / Masaüstüne sürükleme

- Uzak öğeler bir Explorer klasörüne, Windows 11 sekmesine, Masaüstüne veya oradaki bir klasör simgesine bırakıldığında hedef klasör belirlenir ve indirme **ShellDock’un kendi transfer motoruyla** (ilerleme, devam, doğrulama) yapılır. Önceden yalnızca ilerlemesi hiç dolmayan Windows kopyalama penceresi görünüyordu. Hedef çözülemezse (başka uygulama, gezinme bölmesi, sanal klasör) eski sanal dosya aktarımı kullanılır.

## Diğer

- **SHA-256:** Uzak ve yerel dosyalar için “Copy SHA-256”, uzak dosya için “Compare with Local File…”.
- **Ayarlar:** Otomatik yeniden bağlanma, keepalive aralığı, bağlantı zaman aşımı, paralel transfer sayısı, sekmeleri geri yükleme, bağlı sekmeyi kapatmadan önce sorma.
- **Oturum geri yükleme:** Önceki kayıtlı sunucu sekmeleri açılışta bağlantısız olarak geri gelir (macOS sürümündeki gibi).
- **Başlangıç uzak klasörü:** Bağlantı düzenleyicide sunucu başına ilk açılacak klasör.
- Bozuk `workspace.json` artık uygulamanın açılmasını engellemez; dosyanın kopyası saklanır ve kullanıcı bilgilendirilir.

Kurulumdan önce açık ShellDock pencerelerini kapatın. Uygulama kod imzalı değildir.
