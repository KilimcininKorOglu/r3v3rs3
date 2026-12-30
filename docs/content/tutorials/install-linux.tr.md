+++
title = "Linux sunucuya kurulum"
description = "install.sh ile r3v3rs3'ü systemd servisi olarak kurun"
weight = 1
+++

# Linux sunucuya kurulum

`install.sh` release binary'sini indirir, sha256 özetini kontrol eder, admin hesabını oluşturur ve r3v3rs3'ü systemd servisi olarak çalıştırır. Tek bir komut kurar, aynı komut sonra yükseltir.

## Başlamadan önce

Script şunları ister:

- systemd çalışan bir Linux. Başka bir init sisteminde durur.
- `x86_64` veya `aarch64` mimarisi. Başkası için release binary'si yoktur.
- root ve şu komutlar: `curl`, `tar`, `xz`, `sha256sum`, `find`, `systemctl`.

## Adım 1: Script'i çalıştırın

```bash
$ curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh | sudo bash
```

Script bir soru sorar:

1. **Admin WebUI adresi.** Varsayılan `127.0.0.1:46492` değeridir, yani panel yalnız sunucunun kendisinde yanıt verir. `0.0.0.0:46492` değerini yalnız o portu bir firewall veya bir VPN koruyorsa yazın.

Kurulumun son adımı `admin` hesabını oluşturur. `--password` verilmezse script güçlü rastgele bir parola üretir ve bir kez basar:

```
r3-server v2.6.7 is running.

  WebUI:    http://127.0.0.1:46492/
  Binary:   /opt/r3v3rs3/bin/r3-server
  Server:   /usr/local/bin/r3-server
  Agent:    /usr/local/bin/r3-agent
  CLI:      /usr/local/bin/r3
  Config:   /etc/r3v3rs3
  Logs:     /var/log/r3v3rs3 and journalctl -u r3-server
  Service:  systemctl status|restart|stop r3-server
  Add user: /usr/local/bin/r3-server add-user --config-dir /etc/r3v3rs3 <name>

  Admin:    admin
  Password: C579ts1HwZwMB2DpbtvhDTMk

  The script printed the password only here. Store it in a password manager now.
```

Yeni hesabın parolasını seçmek için `--password` verin:

```bash
$ curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh \
    | sudo bash -s -- --password s3cret-PASSWORD
```

Yükseltme mevcut hesapları korur ve parola basmaz. Script, adres loopback dışına bağlanıyorsa WebUI portunu local firewall'da açar: önce çalışan bir firewalld'a veya aktif bir ufw'ya kural ekler. Başka araç yoksa ve catch-all REJECT veya DROP kuralı portu engelliyorsa bir `iptables` accept kuralı ekler. `netfilter-persistent` varsa kuralı kaydeder.

Tüm seçenekler soru sormadan kurmak için de çalışır:

```bash
$ curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh \
    | sudo bash -s -- --webui 0.0.0.0:46492
```

## Adım 2: Servisi kontrol edin

```bash
$ systemctl is-enabled r3-server
enabled
$ systemctl is-active r3-server
active
$ curl -o /dev/null -w '%{http_code}\n' http://127.0.0.1:46492/
200
```

Script `/etc/systemd/system/r3-server.service` dosyasını yazar:

```ini
[Service]
Type=notify
NotifyAccess=main
User=r3v3rs3
Group=r3v3rs3
SupplementaryGroups=docker
AmbientCapabilities=CAP_NET_BIND_SERVICE CAP_DAC_READ_SEARCH CAP_DAC_OVERRIDE CAP_NET_ADMIN
CapabilityBoundingSet=CAP_NET_BIND_SERVICE CAP_DAC_READ_SEARCH CAP_DAC_OVERRIDE CAP_NET_ADMIN
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ProtectKernelTunables=true
ProtectControlGroups=true
ReadWritePaths=/etc/r3v3rs3 /var/log/r3v3rs3 /opt/r3v3rs3/bin -/var/lib/docker/containers
Environment=R3V3RS3_CONFIG_DIR=/etc/r3v3rs3
Environment=R3V3RS3_LOG_DIR=/var/log/r3v3rs3
Environment=R3V3RS3_WEBUI=127.0.0.1:46492
Environment=MALLOC_ARENA_MAX=2
ExecStart=/opt/r3v3rs3/bin/r3-server start
ExecReload=/bin/kill -USR2 $MAINPID
KillSignal=SIGINT
Restart=on-failure
RestartSec=5
LimitNOFILE=1048576
```

`KillSignal=SIGINT` satırı önemlidir: r3-server SIGINT ile düzgün kapanır. `LimitNOFILE=1048576` file descriptor limitini yükseltir, çünkü her bağlantı bir tane ister. `MALLOC_ARENA_MAX=2` satırı glibc'yi iki malloc arenasıyla sınırlar. Bu satır olmadan glibc her yoğun thread'e ayrı bir arena verir ve her arenada serbest bırakılan belleği tutar. Bu yüzden uzun süre çalışan bir sunucu, kullandığından fazla bellek tutar.

Servis root olarak değil, script'in oluşturduğu `r3v3rs3` sistem kullanıcısıyla çalışır. `CAP_NET_BIND_SERVICE`, r3-server'ın 1024 altındaki bir portu ek ayar olmadan açmasını sağlar.

`r3v3rs3` kullanıcısı bu sunucuda düşük yetkili bir hesap değildir. Kullanıcı `docker` grubunun üyesidir ve Docker socket'ine erişim, sunucuda root yetkisine eşittir. `CAP_DAC_READ_SEARCH` ve `CAP_DAC_OVERRIDE`, sunucunun Docker'ın container log dosyalarının boyutunu okumasını ve bu dosyaları boşaltmasını sağlar; bu dosyalar root'a aittir. Linux bu iki yetkiyi tek bir dizinle sınırlayamaz, bu yüzden yetkiler sunucudaki her dosya için geçerlidir. `r3-server` process'ini ele geçiren biri sunucudaki dosyaları okuyabilir ve değiştirebilir. r3v3rs3'ü, sunucunun ulaşmaması gereken hiçbir şeyin bulunmadığı bir makinede çalıştırın ve paneli internete açmayın.

## Adım 3: Paneli açın

Varsayılan adres yalnız sunucuda yanıt verir. Portu dışarı açmak yerine SSH ile ulaşın:

```bash
$ ssh -L 46492:127.0.0.1:46492 kullanici@sunucunuz
```

[http://localhost:46492/](http://localhost:46492/) adresini açın ve Adım 1'deki hesapla giriş yapın. [Başlangıç](@/tutorials/getting-started.tr.md) rehberi ilk port ve ilk proxy ile devam eder.

## Dosyalar nerede

| Yol                          | İçerik                                                                                                                 |
|------------------------------|------------------------------------------------------------------------------------------------------------------------|
| `/opt/r3v3rs3/bin/r3-server` | Sunucunun ve agent'ın binary'si. Dizinde başka dosya yoktur.                                                           |
| `/usr/local/bin/r3-server`   | Binary'nin sembolik linki.                                                                                             |
| `/usr/local/bin/r3-agent`    | Binary'nin sembolik linki.                                                                                             |
| `/usr/local/bin/r3`          | CLI istemci binary'si.                                                                                                 |
| `/etc/r3v3rs3`               | `r3v3rs3.db` (birleşik veritabanı), `r3v3rs3.key` (ana şifreleme anahtarı) ve `certs/`. Dizinin modu `0700` değeridir. |
| `/var/log/r3v3rs3`           | Log sayfasının veritabanı olan `log.db`. Dizinin modu `0750` değeridir.                                                |

Sunucu log'unu `journalctl -u r3-server` gösterir. `/etc/r3v3rs3/r3v3rs3.db` tüm yapılandırma ve durum verilerini, `r3v3rs3.key` ise ana şifreleme anahtarını tutar; bu yüzden bütün dizini yedekleyin ve yedeği koruyun.

Bu modları sunucu da korur: her açılışta iki dizinden diğer izin bitlerini kaldırır, `r3v3rs3.db` ve `log.db` dosyalarını `0600` yapar. Hiçbir bit eklemez, bu yüzden daha sıkı bir mod aynı kalır. Bir dizini değiştirme yetkisi yoksa log'a bir uyarı yazar ve açılır.

Sunucu ve agent güncellemede kendi binary'sini değiştirir, bu yüzden servisler `/opt/r3v3rs3/bin` dizinine yazabilir. Servis dosyaları artık `/usr/local/bin` dizinini onlar için yazılabilir yapmaz. İki sembolik link yine de servis kullanıcısının değiştirebildiği bir dosyaya gider: komut root gerektirmiyorsa onları `sudo` ile çalıştırmayın. 3.10.3 öncesi sürümler binary'yi `/usr/local/bin` dizinine kurdu; taşımak için script'i yeniden çalıştırın.

Çalışan sunucu ayrıca `/etc/r3v3rs3/control.sock` dosyasını `0600` moduyla açar. Bu dosyaya yalnız root ve servis kullanıcısı bağlanabilir.

## Engellenen bir adresi serbest bırakma

Otomatik karantina ve giriş yasağı bir istemci adresini engeller. Engellenen istemci paneli açamaz. Adresi sunucuda servis kullanıcısıyla serbest bırakın:

```bash
$ sudo -u r3v3rs3 /usr/local/bin/r3-server unblock 203.0.113.9 --config-dir /etc/r3v3rs3
203.0.113.9 released: quarantine=true login_ban=false
```

- Tam yolu yazın: RHEL, Rocky ve AlmaLinux'ta sudo'nun `secure_path` değeri `/usr/local/bin` dizinini içermez.

- Komut çalışan sunucuyla `control.sock` üzerinden konuşur. Panel oturumu veya API token'ı gerekmez, çünkü komutu kimin kullanabileceğine dosya izinleri karar verir.
- Çıktı, adresi hangi engelin tuttuğunu gösterir. `login_ban` alanı, paneldeki ve Session kimlik doğrulaması kullanan sitelerdeki [başarısız girişlerin](@/reference/administration.tr.md#basarisiz-girisler) bütün engellerini kapsar. Adres yeniden giriş yapabilir, yeni adreslere kapanmış bir hesaba da girebilir. Workers modunda bu işlem siteleri etkilemez. İki alanda da `false` değeri adresin engelli olmadığı anlamına gelir.
- Denetim kaydı serbest bırakmayı `local-control` hesap adıyla kaydeder.
- `--config-dir` verilmezse komut `R3V3RS3_CONFIG_DIR` değişkenini veya mevcut kullanıcının varsayılan dizinini okur. Bu dizin `/etc/r3v3rs3` değildir.
- Socket'i admin API açar. Bu yüzden `--no-webui` ile çalışan bir sunucunun socket'i yoktur.
- Adresin tekrar engellenmemesi için onu karantinanın izinli adreslerine ekleyin (bkz. [Tehdit Algılama ve Otomatik Karantina](@/reference/server.tr.md#tehdit-algilama-ve-otomatik-karantina)).

## Yükseltme

Aynı komutu tekrar çalıştırın:

```bash
$ curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh | sudo bash
```

- Script binary'yi yeniden adlandırarak değiştirir, çünkü çalışan servis eski dosyayı açık tutar.
- Yapılandırmayı ve hesapları korur. İkinci bir hesap oluşturmaz.
- WebUI sorusunda varsayılan olarak kurulu servisin adresini sunar, yani Enter adresi korur.
- Açık portları yeni sürüme devreder, bu yüzden siteler kapanmaz (bkz. [Kesintisiz Yükseltme](@/reference/server.tr.md#kesintisiz-yukseltme)).
- Servis dosyası veya bir drop-in değiştiyse servisi yeniden başlatır, çünkü yeni süreç ortam değişkenlerini ve sınırları eski süreçten alır. Yeni sürüm portları 90 saniye içinde devralmazsa da servisi yeniden başlatır. Yeniden başlatma sırasında siteler, açık bağlantılar bitene kadar kapalı kalır. Bu süre en çok `shutdown_graceful_timeout` kadardır (varsayılan 30 saniye).
- Ardından WebUI yanıt verene kadar bekler. WebUI 30 saniye sessiz kalırsa `systemctl status` çıktısını ve son 50 journal satırını yazar, sonra durur.

Script, `systemctl daemon-reload` ile önceden yüklenmiş bir drop-in değişikliğini görmez. Böyle bir değişikliği uygulamak için `sudo systemctl restart r3-server` çalıştırın.

`--version` verilmezse script en son sürümü kurar. Bir filoyu adım adım yükseltirken sürümü `--version X.Y.Z` ile sabitleyin.

## Kaldırma

```bash
$ sudo systemctl disable --now r3-server
$ sudo rm /etc/systemd/system/r3-server.service /usr/local/bin/r3-server /usr/local/bin/r3-agent /usr/local/bin/r3
$ sudo rm -r /opt/r3v3rs3
$ sudo systemctl daemon-reload
```

Bu adımlar `/etc/r3v3rs3` ve `/var/log/r3v3rs3` dizinlerini bırakır. Onları yalnız hiçbir sertifikayı ve hesabı saklamayacaksanız silin.

## Agent kurma

Deploy platformunun bir [agent hedefi](@/reference/platform.tr.md#agent-hedefleri), uygulamaları başka bir sunucuda çalıştırır. O sunucuda Docker Engine çalışmalıdır. Master'da platformu açın ve `config.toml` dosyasının `[platform]` bölümüne `agent_port` değerini (agent'lar başka bir ada bağlanıyorsa `agent_host` değerini de) yazın, sonra master'ı yeniden başlatın. Hedefi master'daki **Hedefler** sayfasında ekleyin, sonra sayfanın gösterdiği komutu çalıştırın:

```bash
$ curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh \
    | sudo bash -s -- --agent --master master.example.com:9443
```

Script kayıt token'ını gizli (echo olmadan) ister, böylece secret süreç argümanlarında veya shell geçmişinde görünmez. Aynı binary'yi kurar ve `r3-agent` komutunu `r3-agent` systemd servisi olarak çalıştırır:

```ini
[Service]
Type=simple
User=r3v3rs3
Group=r3v3rs3
SupplementaryGroups=docker
AmbientCapabilities=CAP_DAC_READ_SEARCH CAP_DAC_OVERRIDE CAP_NET_ADMIN
CapabilityBoundingSet=CAP_DAC_READ_SEARCH CAP_DAC_OVERRIDE CAP_NET_ADMIN
Environment=R3V3RS3_AGENT_MASTER=master.example.com:9443
Environment=R3V3RS3_AGENT_DATA_DIR=/var/lib/r3v3rs3-agent
EnvironmentFile=-/var/lib/r3v3rs3-agent/token.env
ExecStart=/opt/r3v3rs3/bin/r3-server agent
KillSignal=SIGINT
Restart=always
RestartSec=5
```

Servis root olarak çalışmaz. Script'in oluşturduğu `r3v3rs3` sistem kullanıcısıyla çalışır ve kernel modülü yükleyemez. Capability'ler agent'ın Docker container log'larını yönetmesini, güncellemede kendi binary'sini değiştirmesini ve firewall tablosunu tutmasını sağlar. Ancak `docker` grubu agent'a Docker üzerinde tam yetki verir ve bu yetki host üzerinde root erişimine eşittir.

Eski bir sürümle kurulan agent, siz script'i `--agent` ile yeniden çalıştırana kadar root olarak çalışır. **Hedefler** sayfasından yapılan güncelleme yalnız binary'yi değiştirir, servis dosyasına dokunmaz.

Token yalnız agent kaydolana kadar `token.env` dosyasında (mod `0600`) kalır. Script kayıt için en fazla 30 saniye bekler, sonra dosyayı siler. Kayıt başarısız olursa journal'ın son 50 satırını yazar ve durur. Agent bağlıyken **Hedefler** sayfası hedefi **Bağlı** olarak gösterir.

Agent'ı güncellemek için script'i token vermeden `--agent` ile yeniden çalıştırın. Sunucuyu yeniden kaydetmek için **Hedefler** sayfasında **Yeni token** oluşturun ve onu `--token` ile verin. Agent'ı kaldırmak için:

```bash
$ sudo systemctl disable --now r3-agent
$ sudo rm /etc/systemd/system/r3-agent.service
$ sudo systemctl daemon-reload
```

`/var/lib/r3v3rs3-agent` dizini agent'ın key'ini ve Compose uygulamalarının dosyalarını tutar.

## Diğer kurulum yolları

- [Releases sayfası](https://github.com/KilimcininKorOglu/r3v3rs3/releases): elle kurulum için derlenmiş binary arşivleri. Binary'yi `PATH` içine koyun ve kendi unit dosyanızı yazın.

## Sonraki adımlar

- [Başlangıç](@/tutorials/getting-started.tr.md): ilk port ve ilk proxy.
- [Yapılandırma dosyaları](@/reference/storage.tr.md#yapilandirma-dosyalari): yapılandırma dizinindeki her dosyanın içeriği.
