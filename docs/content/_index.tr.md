+++
title = "r3v3rs3"
sort_by = "weight"
+++

[![GitHub release](https://img.shields.io/github/v/release/KilimcininKorOglu/r3v3rs3)](https://github.com/KilimcininKorOglu/r3v3rs3/releases)
[![GitHub license](https://img.shields.io/github/license/KilimcininKorOglu/r3v3rs3.svg)](https://github.com/KilimcininKorOglu/r3v3rs3/blob/main/LICENSE)
[![Rust](https://github.com/KilimcininKorOglu/r3v3rs3/actions/workflows/rust.yml/badge.svg)](https://github.com/KilimcininKorOglu/r3v3rs3/actions/workflows/rust.yml)

r3v3rs3, Rust ile yazılmış bir reverse proxy sunucusudur. TCP, UDP, TLS, HTTP ve WebSocket bağlantılarını proxy'ler, gelen HTTP/3 bağlantılarını da kabul eder. Uygulamaları container olarak deploy eder ve alan adlarını kendi proxy'leri üzerinden yönlendirir. [Taxy](https://github.com/picoHz/taxy) projesinin bir fork'udur.

Ayarları tarayıcıdan yaparsınız. Tek bir binary hem proxy'yi hem de İngilizce ve Türkçe WebUI'yi taşır; her port, proxy, sertifika ve hesap bu WebUI'de bir formdur. Değişiklik yeniden başlatmadan uygulanır. Aynı işlemler yönetim API'si üzerinden de yapılır. r3v3rs3 proxy'lerini Docker etiketlerinden veya etcd key'lerinden de oluşturabilir.

# Temel özellikler

## Proxy

- TCP, UDP, TLS, HTTP/1.1 ve HTTP/2 proxy'leri. HTTP upgrade ve WebSocket bağlantıları da buna dahildir.
- Gelen bağlantılar için HTTP/3. Bir `alt-svc` header'ı tarayıcıya QUIC portunu bildirir. Upstream bağlantıları HTTP/2 veya HTTP/1.1 kullanır. WebTransport desteği yoktur.
- Host adına (tam, wildcard veya regex) ve yola göre routing. Porttaki bütün proxy'ler içinde yolu en uzun eşleşen route kazanır, yani proxy'lerin ve route'ların sırası sonucu değiştirmez.
- Yol yeniden yazma (önek silme, regex ile değiştirme, önek ekleme), yönlendirme kuralları ve sabit yanıtlar.
- HTTP proxy için ana alan adı: proxy'nin başka bir virtual host'una gelen istek, ana alan adındaki aynı yola ve sorguya tek bir 301 ile yönlendirilir.
- HTTP proxy başına bakım modu, özel hata sayfaları ve birden çok proxy'nin paylaştığı hata sayfası temaları.
- Bir route, proxy'sinin ayarlarının yerine kendi ayarını koyabilir: timeout'lar, yeniden deneme, rate limit, eşzamanlı istek sınırı, IP filtresi, kimlik doğrulama, erişim listesi, header kuralları, gövde boyutu, sticky session, bot engelleme ve akış önceliği.
- Yük dengeleme: round robin, en az bağlantı, rastgele, ilk sağlıklı sunucu, istemci IP hash'i, GeoIP yakınlığı ve en düşük gecikme. Her sunucunun 0 ile 65535 arasında bir ağırlığı vardır.
- Aktif ve pasif sağlık kontrolü (gRPC sağlık protokolüyle de), circuit breaker, imzalı cookie ile sticky session, yeniden deneme ve yüzde ile istek yansıtma.
- Upstream connect ve request timeout'ları. Upstream sunucuları, birden çok adresi olan host adlarından veya DNS SRV kayıtlarından (`http+srv://` URL'leri) gelebilir. TTL bitince ad yeniden çözümlenir.
- TLS veya h2c üzerinden gRPC, tarayıcılar için gRPC-Web dönüşümü ve servisleri server reflection ile okuyan gRPC test konsolu.
- İstemci başına UDP oturumları: boşta kalma timeout'u ve port başına en çok 10.000 oturum.
- TCP ve UDP için port aralıkları ve upstream sunucuya istemcinin adresini gösteren şeffaf mod ([Portlar](@/reference/ports.tr.md)).
- Güvenilen yük dengeleyicilerden kabul edilen ve upstream sunuculara gönderilen PROXY protocol v1 ve v2.
- HTTP/2 ve HTTP/3 için genel ve port başına akış önceliği (RFC 9218) ve flood limitleri.
- HTTPS portlarında TLS 1.3 0-RTT erken veri. Yalnız güvenli method'lar kabul edilir (RFC 8470) ve tekrar gönderilen istekler reddedilir. HTTP/3 portları erken veri kabul etmez.
- İsteklerin header'larını ve gövdelerini gösteren, isteği yeniden gönderebilen canlı istek görünümü. Açık bağlantılar da listelenir ve tek tek kapatılabilir ([Proxy'ler](@/reference/proxies.tr.md)).

## Güvenlik ve istek kontrolü

- Proxy ve route başına adrese, ağa veya ülkeye göre IP izin ve engelleme listeleri. MaxMind GeoLite2 veritabanı otomatik güncellenebilir. Erişim listeleri, IP filtresini ve kimlik doğrulamayı tek bir ad altında taşır.
- İstemci başına burst'ü ve `Retry-After` header'ı olan rate limit, eşzamanlı istek sınırı ve istek gövdesi boyut sınırı.
- Her sitenin önünde kimlik doğrulama: Basic auth, Bearer token'ları, dahili OpenID Connect girişi, forward auth (oauth2-proxy, Authelia) veya panel hesapları. Giriş denemesi limitleri de vardır.
- Bilinen zayıf yolları deneyen veya art arda hataya yol açan istemciler her portta otomatik karantinaya alınır. Hiç engellenmeyecek adresler için bir liste vardır ([Otomatik karantina](@/reference/server.tr.md#tehdit-algilama-ve-otomatik-karantina)).
- Yapay zekâ kazıyıcılarına ve tarayıcı botlara karşı bot engelleme.
- İsteğe bağlı sunucu güvenlik duvarı: yalnız r3v3rs3'ün, SSH'nin, uygulamalarınızın ve sizin eklediğiniz portları açan bir nftables tablosu ([Sunucu güvenlik duvarı](@/reference/firewall.tr.md)).
- Sekiz bilinen CDN'in (Cloudflare, Fastly, Amazon CloudFront, Bunny, Gcore, KeyCDN, Imperva, Google Cloud Load Balancing) ve güvenilen proxy'lerin arkasındaki gerçek istemci IP'si bulunur. CDN aralıkları her gün yenilenir. Güvenilmeyen karşı uçlardan gelen sahte istemci IP header'ları silinir.
- `{client_ip}`, `{host}` ve `{request_id}` gibi değişkenler kullanan istek ve yanıt header kuralları. A+ ile F arasında puan veren güvenlik header'ı profilleri.
- brotli, zstd, gzip ve paylaşılan sözlüklerle (RFC 9842) yanıt sıkıştırma.
- ETag ve Last-Modified ile yeniden doğrulama yapan, purge API'si olan ve bellekte tutulan HTTP cache.
- Mutual TLS: port veya route başına istemci sertifikası doğrulaması ve upstream sunuculara istemci sertifikası.

## Sertifikalar

- Yüklenen veya kendinden imzalı sunucu, istemci ve kök sertifikaları.
- HTTP-01, TLS-ALPN-01 ve DNS-01 challenge'larıyla ACME v2 (örneğin Let's Encrypt). DNS-01 wildcard sertifikaları da alır. DNS-01 dört yolla çalışır: 12 DNS sağlayıcısının API'si, webhook, program izin listesi olan bir exec komutu veya TSIG'li RFC 2136. Başkasına ait alan adları için CNAME yetkilendirmesi kullanılabilir.
- Alan adlarınız için sizin istemediğiniz sertifikaları bildiren Certificate Transparency izlemesi.
- Panelde ve webhook bildirimi olarak sertifika süresi uyarıları ([Sertifikalar ve ACME](@/reference/certificates.tr.md)).

## Yönetim

- WebUI'ı içinde taşıyan tek bir binary. WebUI İngilizce ve Türkçedir ve açık, koyu ve sistem temaları vardır. Ayar değişiklikleri yeniden başlatmadan uygulanır.
- Yapılandırma ve durum için tek bir SQLite veritabanı (`r3v3rs3.db`). DNS kimlik bilgileri, ACME hesapları ve uygulama secret'ları ayrı bir anahtar dosyasıyla şifrelenir ([Yapılandırma ve veri depolama](@/reference/storage.tr.md)).
- OpenAPI dokümanı ve Swagger UI sunan yönetim API'si ([Yönetim API'si](@/reference/administration.tr.md#yonetim-api-si)).
- Claude Code gibi yapay zekâ istemcileri için `/api/mcp` üzerinde OAuth 2.1 veya API token'ı ile çalışan MCP sunucusu. Script'ler ve terminal için, YAML ve JSON manifest'lerini de uygulayan `r3` komut satırı istemcisi ([MCP ve CLI](@/reference/mcp-and-cli.tr.md)).
- `GET /api/metrics` üzerinde Prometheus metrikleri, hazır bir Grafana panosu ve `/healthz` ile `/readyz` kontrolleri ([Metrics](@/reference/server.tr.md#metrics)).
- Yüksek gecikme, hata oranı ve istek hızı için, ayrıca sunucunun disk alanı, bant genişliği, file descriptor'ları ve soketleri için uyarılar. Uyarılar panelde görünür ve webhook ile gönderilir.
- `admin`, `editor` ve `viewer` rolleri olan hesaplar, hesap başına proxy listesi, TOTP, passkey, API token'ları ve saklama süreli denetim kaydı ([Hesaplar](@/reference/accounts.tr.md)).
- Saatlik dosya döndürmesi olan, text veya JSON biçiminde erişim ve sunucu log'ları. İstek ID'si ve W3C trace context, isteği log satırlarıyla eşleştirir ([Loglama](@/reference/administration.tr.md#log)).
- Yapılandırmayı dışa ve içe aktarma. Bütün sunucuyu geri yükleyen, S3'te kopyası tutulabilen şifreli felaket kurtarma yedekleri.
- Kurulum script'i, panel veya `systemctl reload r3-server` ile kesintisiz yükseltme. Daha yeni bir release varsa panel bunu bildirir ([Kesintisiz yükseltme](@/reference/server.tr.md#kesintisiz-yukseltme), [Panelden yükseltme](@/reference/server.tr.md#panelden-yukseltme)).
- Portları sunan isteğe bağlı worker süreci. Bu süreç çökerse panel açık kalır ([Sunucu işletimi](@/reference/server.tr.md)).
- Docker etiketleri ve etcd ile servis keşfi. Keşfedilen proxy'ler salt okunurdur. Proxy olamayan bir tanım, proxy listesinde bildirilir ([Servis keşfi](@/reference/discovery.tr.md)).

## Deploy platformu

- Registry image'ından, Dockerfile'ı olan bir Git repository'sinden veya bir Git repository'sindeki Docker Compose dosyasından uygulamalar.
- Proxy'yi ancak yeni container sağlık kontrolünden geçince değiştiren blue-green deployment'lar ve önceki bir deployment'ı geri alma.
- r3v3rs3 uygulamaların alan adlarını kendisi yönlendirir ve sertifikalarını ACME ile alır. Alan adı ve proxy ayarları yeni bir deployment olmadan uygulanır.
- Katalogdaki bir uygulamayı, image veya Compose, tek tıkla kuran App Store. Katalog her gün yenilenir.
- Tek tıkla PostgreSQL, MariaDB, MySQL, MongoDB ve Redis. Parola üretilir ve bağlantı değişkenleri veritabanını kullanan uygulamalara eklenir. Veritabanı kopyalanabilir ve okuma replikaları oluşturulabilir.
- S3, SFTP veya rsync ile kopyalanan zamanlanmış veritabanı yedekleri, geri yükleme testleri ve istenen saniyeye geri dönüş.
- Git sağlayıcı bağlantıları: r3v3rs3'ün bir manifest'ten oluşturduğu GitHub App (GitHub Enterprise Server'da da) ve GitLab ile Gitea için OAuth uygulamaları. Bağlantı repository'leri ve branch'leri listeler. Private repository'leri clone eder ve push webhook'unu kurar.
- GitHub, GitLab, Gitea, Forgejo veya genel bir HMAC göndericisinden gelen push webhook'ları deployment başlatır. Pull request'ler için geçici önizleme deployment'ları oluşturulur.
- Örneğin veritabanı migration'ları için deployment kancaları. Deployment öncesindeki kanca başarısız olursa çalışan sürüm yayında kalır.
- Deployment'lar için elle onay ve zaman aralığı.
- Projeler ve ortamlar, şifreli ortam değişkenleri, uygulamaların paylaştığı değişken grupları ve Compose dosyaları için üretilen secret'lar.
- Her uygulama için web terminali, volume dosya yöneticisi, volume yedekleri, canlı log ve zamanlanmış komutlar.
- CPU ve bellek sınırları, kullanım grafikleri, CPU kısıtlaması ve belleği biten container'lar için uyarılar.
- Private registry'ler, isteğe bağlı otomatik deployment ile yeni image kontrolü, eski image'ların ve build cache'inin temizliği.
- Deployment, yedek, güvenlik ve sistem olayları için giden webhook'lar.
- Agent hedefleri uygulamaları başka sunucularda çalıştırır. Bir uygulamanın replikaları birden çok sunucuda çalışabilir. Agent, tek seferlik kayıttan sonra master'a mTLS ile bağlanır ve kendisi port açmaz ([Deploy platformu](@/reference/platform.tr.md)).

# Kurulum

```bash
curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh | sudo bash
```

[Linux sunucuya kurulum](@/tutorials/install-linux.tr.md) rehberi seçenekleri, yolları, yükseltmeyi, kaldırmayı ve release arşivleriyle kurulumu anlatır.

# Geliştirme

Ayrıntılar için [Geliştirme](@/reference/development.tr.md) bölümüne bakın.

# İlk kurulum

Admin hesabı oluşturmak, sunucuyu başlatmak ve ilk proxy'nizi kurmak için [Başlangıç](@/tutorials/getting-started.tr.md) rehberini izleyin.
