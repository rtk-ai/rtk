<p align="center">
  <img src=".github/assets/rtk-banner.png" alt="RTK — Rust Token Killer. Daha az token, daha çok olanak.">
</p>

<p align="center">
  <strong>Yapay zekâ kodlama ajanları için maliyet azaltma motoru.</strong>
  <br>
  Kurup unutun; işlem hatlarıyla dilediğiniz kadar ileri gidin.
</p>

<p align="center">
  <a href="https://github.com/rtk-ai/rtk/actions"><img src="https://github.com/rtk-ai/rtk/workflows/Security%20Check/badge.svg" alt="CI"></a>
  <a href="https://github.com/rtk-ai/rtk/releases"><img src="https://img.shields.io/github/v/release/rtk-ai/rtk" alt="Release"></a>
  <a href="#sürümler-ve-lisans"><img src="https://img.shields.io/badge/license-Apache--2.0%20%2B%20BUSL--1.1-blue.svg" alt="License: Apache-2.0 and BUSL-1.1"></a>
  <a href="https://discord.gg/RySmvNF5kF"><img src="https://img.shields.io/discord/1470188214710046894?label=Discord&logo=discord" alt="Discord"></a>
  <a href="https://formulae.brew.sh/formula/rtk"><img src="https://img.shields.io/homebrew/v/rtk" alt="Homebrew"></a>
</p>

<p align="center">
  <a href="#kur-ve-unut">Kurulum</a> &bull;
  <a href="https://www.rtk-ai.app/pipelines/">İşlem hatları</a> &bull;
  <a href="https://www.rtk-ai.app/docs/">Belgeler</a> &bull;
  <a href="https://www.rtk-ai.app">Web sitesi</a> &bull;
  <a href="https://pro.rtk-ai.app">RTK Pro</a> &bull;
  <a href="https://discord.gg/RySmvNF5kF">Discord</a>
</p>

<p align="center">
  <a href="README.md">English</a> &bull;
  <a href="README_fr.md">Français</a> &bull;
  <a href="README_zh.md">中文</a> &bull;
  <a href="README_ja.md">日本語</a> &bull;
  <a href="README_ko.md">한국어</a> &bull;
  <a href="README_es.md">Español</a> &bull;
  <a href="README_pt.md">Português</a> &bull;
  <a href="README_tr.md">Türkçe</a>
</p>

<p align="center">
  <img src=".github/assets/companies.png" alt="Microsoft, Google, Amazon ve 1.100’den fazla şirkette RTK’ye yıldız veren geliştiriciler.">
</p>

**① Kurun ve unutun: %90'a varan oranda daha az komut çıktısı.**
Test çalıştırmaları, farklar, günlükler ve derlemeler, ajanınız okumadan önce sıkıştırılır. 100'den fazla komut, komut başına 25 ms'nin altında ek süre, sıfır yapılandırma; çalışma biçiminiz değişmez. `rtk gain` ne kadar tasarruf ettiğinizi gösterir.

**② İşlem hatlarıyla istediğiniz kadar ileri gidin.**
Büyük okumaları daha ucuz bir modele verin, bash dışındaki çıktıları da sıkıştırın, istem önbelleğini bozmadan API trafiğini temizleyin. Ajandan bağımsız tek bir dosya yeterlidir: yerleşik bir işlem hattıyla başlayın, paylaşılan birini kurun veya kendinizinkini yazıp paylaşın.
85 bin geliştiricinin yıldız verdiği bash sıkıştırıcısını topluluk geliştirdi. Topluluk şimdi işlem hatları geliştiriyor: bugün listelenenlerin en iyisi, [yazarının kıyaslamasında](https://www.rtk-ai.app/pipelines/) toplam maliyeti %20,2 azaltıyor.

**Şirket genelinde ajan mı kullanıyorsunuz?** [RTK Pro](https://pro.rtk-ai.app) tüm yapay zekâ ajanları için kontrol katmanıdır. [RTK Pro'yu keşfedin ↓](#şirket-genelindeki-ajanları-takip-edin)

## Kur ve unut

<p align="center">
  <img src=".github/assets/demo.gif" alt="Terminal örneğinde Claude başarısız üç testi listeliyor ve rtk gain yüzde 93,3 tasarruf gösteriyor.">
</p>

RTK, yapay zekâ kodlama ajanlarının okuduğu komut çıktısını sıkıştırır. Test çalıştırmaları, farklar, günlükler ve derlemeler ajanınız okumadan önce işlenir. 100'den fazla komut desteklenir; işlem başına ek yük 25 ms'nin altındadır. Yapılandırma gerekmez ve çalışma biçiminiz değişmez. `rtk gain` ile tasarrufunuzu görün.

### Kurulum

**Homebrew ile macOS ve Linux**

```bash
brew install rtk
```

**Windows, winget ile**

```powershell
winget install rtk-ai.rtk
```

**Linux, macOS, WSL veya Windows'ta Git Bash**

```bash
curl -fsSL https://raw.githubusercontent.com/rtk-ai/rtk/refs/heads/master/install.sh | sh
```

Ardından RTK'yi ajanınıza bağlayın ve ajanı yeniden başlatın:

```bash
rtk init -g                      # menü: ajanlarınızı işaretleyin, sonra bir işlem hattı seçin
rtk init -g --agent claude       # veya menü olmadan tek bir ajanı doğrudan kurun
```

Ajan `git status` çalıştırdığında RTK `rtk git status` komutunu çalıştırır; ajan 40 satır yerine 3 satırlık özet okur. Öğrenmeniz veya ayrıca çağırmanız gereken bir şey yoktur. RTK'yi güncellemek bu işleyişi değiştirmez.

> crates.io'da "rtk" adını taşıyan başka bir proje de bulunuyor. Doğru projeyi kurduğunuzu `rtk gain` komutuyla kontrol edin: tasarruf panosu görünmelidir; "command not found" hatası değil.
>
> Cargo, önceden derlenmiş ikili dosyalar, yerel Windows kurulumu, WSL ve kaldırma bilgileri: [Kurulum rehberi](https://www.rtk-ai.app/docs/getting-started/installation/). Ajan bazında kurulum ve `--dry-run`: [Hızlı başlangıç](https://www.rtk-ai.app/docs/getting-started/quick-start/).

## Tasarrufu ölçün: `rtk gain`

RTK'nin işlediği her komut bilgisayarınızda sayılır. Tek komutla bugünkü ve kurulumdan bu yana elde edilen tasarrufu görebilirsiniz.

```bash
rtk gain                        # Özet istatistikler
rtk gain --graph                # Son 30 günün ASCII grafiği
rtk gain --history              # Son komut geçmişi
rtk gain --daily                # Günlük döküm
rtk gain --all --format json    # Panolar için JSON dışa aktarımı

rtk discover                    # Kaçırılan tasarruf fırsatlarını bul
rtk discover --all --since 7    # Tüm projeler, son 7 gün

rtk session                     # Son oturumlarda RTK kullanımını göster
```

**Sayılar ne anlama geliyor?** Sıkıştırıcı, ajanın okuduğu **komut çıktısını** azaltır. Komut çıktısı, girdi tokenlarının; girdi tokenları da toplam ücretin yalnızca bir bölümüdür. Dolayısıyla komut çıktısında %90 azalma, maliyette %90 azalma anlamına gelmez. Token sayısı `bayt / 4` olarak tahmin edilir; yüzdeler güvenilir, mutlak değerler yaklaşık değerlerdir.

Bir haftalık veri toplandıktan sonra `rtk gain`, en fazla günde bir kez ve yalnızca terminalde RTK Pro hakkında tek satırlık bir not gösterir. Kapatmak için `config.toml` dosyasındaki `[display]` bölümüne `pro_hint = false` ekleyin.

[Ayrıntılı açıklama: RTK tasarrufu nasıl hesaplar?](docs/guide/resources/savings-explained.md) • [Token tasarrufu analizleri](https://www.rtk-ai.app/docs/analytics/gain/)

## Hazır gelen bash sıkıştırıcısı

<p align="center">
  <img src=".github/assets/before-after.png" alt="48 testlik örnekte RTK, 71 satırlık çıktıyı hata konumu ve test özetiyle birlikte 11 satıra indirir.">
</p>
85 bin geliştiricinin yıldız verdiği bölüm. 200'den fazla katkıcı tarafından gerçek komut çıktıları temel alınarak geliştirildi; yayımlanması için her filtrenin çıktıyı en az %20 azaltması gerekir.

| İşlem | Ajanın okuduğu |
|---|---|
| `cargo test` / `npm test` / `pytest` / `go test` | Yalnızca başarısız testler ve ilgili assertion'lar; başarılı testler tek bir sayıya indirilir |
| `git status` / `git diff` / `git log` | Kısa durum, azaltılmış fark bağlamı, her commit için tek satır |
| `git add/commit/push` | İlerleme çıktısı yerine bir onay satırı |
| `ls` / `tree` / `grep` / `rg` | Sayımlı ağaçlar, dosyaya göre gruplanmış eşleşmeler, kısaltılmış uzun satırlar |
| `ruff check` / `eslint` / `cargo clippy` | Kurala ve dosyaya göre gruplanmış sonuçlar |
| `docker ps` / `kubectl` | Yalnızca gerekli alanlar |

Git, GitHub CLI, Cargo/Rust, JavaScript (npm, pnpm, vitest, jest, tsc, Next.js, Angular, Playwright, Prisma), Python (ruff, pytest, mypy, pip), Go (go test, golangci-lint), Ruby, .NET, JVM (Gradle, Maven), PHP, Docker, Kubernetes, AWS, Terraform ve dosya/arama araçları dâhil 100'den fazla komut desteklenir. Komutların ve filtrelerin tamamı: [RTK'nin optimize ettikleri](https://www.rtk-ai.app/docs/resources/what-rtk-covers/).

**Üç garanti**

- **Asla engellemez.** Filtre başarısız olursa ham çıktıyı alırsınız; komutun çıkış kodu değiştirilmeden aktarılır.
- **Daha kötü sonuç vermez.** RTK, komutun ürettiğinden daha fazla çıktı vermez.
- **Hiçbir şey kaybolmaz.** Kısaltılan çıktı tam sürümün yerini belirtir. `rtk bypass` herhangi bir komutu filtrelemeden çalıştırır; bu kullanım `rtk gain` içinde de kaydedilir:

```bash
rtk bypass git log --oneline -20        # Tam git günlüğü, kısaltma yok
rtk bypass npm install express          # Ham npm çıktısı
```

Kanca, kabuk komutlarını yeniden yazar. `Read`, `Grep` ve `Glob` gibi yerleşik araçlar varsayılan olarak değiştirilmeden çalışır; Claude Code'da bir işlem hattı bunları da sıkıştırabilir.

> **RTK istem önbelleğini bozar mı?** Hayır. Çıktı konuşmaya eklenmeden önce bir kez filtrelenir. [Ayrıntılar](docs/guide/resources/troubleshooting.md#does-rtk-break-claudes-prompt-cache).

## Daha ileri gitmek için: işlem hatları

<p align="center">
  <img src=".github/assets/go-further.png" alt="İşlem hatları komut ve araç çıktılarını sıkıştırır, büyük dosyaları daha ekonomik modellere yönlendirir ve proxy üzerinden API trafiğini azaltır.">
</p>
RTK varsayılan olarak komut çıktısını sıkıştırır. Daha fazlası için işlem hattı kullanabilirsiniz: bu küçük dosya, RTK'ye ajanınızın okuduğu ve gönderdiği içerikle ne yapacağını söyler. İşlem hattı yoksa yalnızca sıkıştırıcı çalışır; işlem hattı özellikleri teker teker ekler ve istediğiniz zaman kaldırabilirsiniz.

**Kullanıcıların ilk açtığı özellikler**

- **Ajanın okuduğu her şeyi sıkıştırın:** grep sonuçları, web sayfaları, kilit dosyaları ve RTK filtresi olmayan diğer çıktılar (Claude Code).
- **Büyük dosyaları seçtiğiniz daha ucuz bir modele okutun.** Dosya ajanınızın bağlamına hiç girmez (kendi API anahtarınızla Claude Code).
- **Ajanınızın her turda yeniden gönderdiği API trafiğini temizleyin** ve istem önbelleğini koruyun (isteğe bağlı proxy ile).
- **Ajanın daha az yazmasını sağlayın:** kısa anlatım; kod, yollar, komutlar ve hatalar eksiksiz kalır (tüm ajanlar).

Bunların her biri yerleşik bir işlem hattıdır ve tek satırla etkinleştirilir. [rtk-ai.app/pipelines](https://www.rtk-ai.app/pipelines/) sayfasında topluluğun paylaştığı işlem hatlarını, sağladıkları tasarrufları ve ölçüm yöntemlerini görebilirsiniz.

```bash
rtk pipeline add github:user/repo        # Paylaşılan işlem hattını kontrol et ve kur
```

İşlem hattı komutları yeniden yazabilir ve içeriği tanımladığı modellere gönderebilir; bu yüzden kurmadan önce dosyasını okuyun. Bir kez yazılan işlem hattı, ilgili ajanın kancalarının izin verdiği ölçüde RTK'nin desteklediği tüm ajanlarda çalışır: [Ajan kapsamı](https://www.rtk-ai.app/docs/resources/agent-coverage/).

[İşlem hatları](https://www.rtk-ai.app/docs/pipelines/overview/) • [Yerleşik işlem hatları](https://www.rtk-ai.app/docs/pipelines/reference-pipelines/) • [İşlem hattı yazımı](https://www.rtk-ai.app/docs/pipelines/writing-pipelines/) • [İşlem hattı komutları](https://www.rtk-ai.app/docs/pipelines/commands/)

### RTK Proxy (isteğe bağlı)

`rtk-proxy` arka plan hizmeti, işlem hattını ajanınızın **sağlayıcı API trafiğine** uygular: istem önbelleğini bozmadan modellerin ihtiyaç duymadığı baytları çıkarır ve daha ucuz modellere yönlendirilen çağrıları ajanınızın zaten gönderdiği kimlik bilgileriyle iletir. Böylece bu çağrılar `rtk gain` içinde görünür. `rtk init -g` kurulumu önerir ve `rtk-proxy` kurulu değilse indirir; `rtk claude` hizmeti başlatıp Claude'u proxy üzerinden açar.

```bash
rtk claude              # Gerekirse hizmeti başlatır ve Claude'u proxy üzerinden açar
rtk llm-proxy status    # Çalışıyor mu?
rtk gain                # Tasarruf, komut filtreleme ve proxy kullanımını göster
```

Ayrı bir ikili dosyadır; ayrı lisansı (BUSL-1.1) ve `rtk-proxy-<target>` arşivi vardır. `rtk`, bunu kendi içine bağlamaz; arka plan hizmeti sorusuna Yes yanıtı verirseniz `rtk init -g`, rtk sürümünüze uygun arşivi indirir ve sağlama toplamını doğrular. Tek bir yerel komutu filtresiz çalıştıran `rtk bypass` ile aynı şey değildir.

[RTK Proxy kurulumu ve komutları](https://www.rtk-ai.app/docs/proxy/overview/) • [Proxy sıkıştırma ayrıntıları](https://www.rtk-ai.app/docs/proxy/compression/) • [Proxy yapılandırması](https://www.rtk-ai.app/docs/proxy/configuration/)

## Şirket genelindeki ajanları takip edin

<p align="center">
  <img src=".github/assets/rtk-pro.png" alt="RTK Pro ile ekiplerin harcamalarını, erişim kurallarını ve ajan etkinliklerini izleyin.">
</p>
RTK her geliştiricinin bilgisayarında çalışır. **[RTK Pro](https://pro.rtk-ai.app)** ajanları şirket genelinde tek bir kontrol katmanında birleştirir:

- **Ağ geçidi:** Tüm yapay zekâ çağrıları tek bir noktadan geçer.
- **Maliyet kontrolü:** Ekip, kişi ve modele göre harcamalar; israfı azaltan ve gerektiğinde harcamayı durduran bütçeler.
- **Shield:** Gizli bilgiler ve kişisel veriler herhangi bir modele ulaşmadan maskelenir.
- **İlkeler:** Riskli komutlar çalıştırılmadan önce durdurulur.
- **Ekip kataloğu:** Beceriler, MCP sunucuları ve işlem hatları ekip ve projelere atanır.
- **Denetim günlüğü:** Kimin ne yaptığı ve buna izin verilip verilmediği kaydedilir.

Geliştiricinin çalışma biçimi değişmez. Gizli değerler bilgisayarın dışına çıkmaz. Komut satırı aracı ücretsiz ve açık kaynaklı kalır.

| **Tek geliştirici** | **Ekibiniz veya şirketiniz** |
|---|---|
| **Dev** planı: tek geliştirici için koruma önlemleri ve analiz. Proje ve modele göre harcama panosu, bilgisayarınızda Shield ve ilkeler. | **Teams**, **Business** ve **Enterprise**: SSO ve denetim günlüğüyle her geliştirici için kontrol katmanı; şirket içinde dağıtım ve özel SLA seçenekleri. |
| [Planlar ve içerikleri](https://pro.rtk-ai.app/pricing) | [Ekip planları](https://pro.rtk-ai.app/pricing) • [İletişim](https://pro.rtk-ai.app/contact) |

## Ajanınızla birlikte çalışır

RTK, 18 yapay zekâ kodlama aracını destekler. **Kanca** veya **eklenti** ile `rtk init` kurulumu yapar ve sıkıştırma otomatik gerçekleşir. **Kural dosyası** kullanıldığında RTK, modelden `rtk` komutlarını tercih etmesini ister.

Terminalde `rtk init -g`, kullanıcı hesabınız için kurabileceği ajanların menüsünü gösterir. Bilgisayarınızda bulunan ajanlar önceden işaretlidir; böylece birkaçını aynı anda kurabilirsiniz. Aşağıdaki her satır tek bir ajanı doğrudan kurar; betikler ve CI işleri de bu komutları kullanır.

| Araç | Kurulum | Yöntem |
|---|---|---|
| **Claude Code** | `rtk init -g --agent claude` | Kanca |
| **GitHub Copilot** (VS Code, CLI) | `rtk init -g --copilot` | Kanca |
| **Cursor** | `rtk init -g --agent cursor` | Kanca |
| **Gemini CLI** | `rtk init -g --gemini` | Kanca |
| **Codex** | `rtk init -g --codex` | Kanca |
| **Mistral Vibe** | `rtk init -g --agent vibe` | Kanca |
| **Factory Droid** | `rtk init -g --agent droid` | Kanca |
| **Trae** | `rtk init --agent trae` (veya `-g`) | Kanca |
| **OpenCode** (1.18.29+) | `rtk init -g --opencode` | Eklenti |
| **OpenClaw** | `openclaw plugins install ./openclaw` | Eklenti |
| **Pi** / **Oh My Pi** | `rtk init -g --agent pi` / `--agent omp` | Eklenti |
| **Hermes** | `rtk init --agent hermes` | Eklenti |
| **Windsurf** | `rtk init -g --agent windsurf` | Kural dosyası |
| **Cline / Roo Code** | `rtk init --agent cline` | Kural dosyası |
| **Kilo Code** | `rtk init --agent kilocode` | Kural dosyası |
| **Google Antigravity** | `rtk init --agent antigravity` (veya `-g`) | Kural dosyası |
| **Kimi AI** | `rtk init --agent kimi` | Kural dosyası |

Ajan bazında kurulum, kanca API'lerinin izin verdikleri ve geçersiz kılma ayarları: [Desteklenen ajanlar](https://www.rtk-ai.app/docs/getting-started/supported-agents/) • [Ajan kapsamı](https://www.rtk-ai.app/docs/resources/agent-coverage/)

## Belgeler

**[rtk-ai.app/docs](https://www.rtk-ai.app/docs/)** tam kullanıcı kılavuzudur.

| Belge | İçerik |
|---|---|
| [Kurulum](https://www.rtk-ai.app/docs/getting-started/installation/) | Tüm kurulum yöntemleri, Windows, WSL ve kaldırma |
| [Hızlı başlangıç](https://www.rtk-ai.app/docs/getting-started/quick-start/) | Ajan kurulumu, `--dry-run`, ilk tasarruf |
| [Desteklenen ajanlar](https://www.rtk-ai.app/docs/getting-started/supported-agents/) | Kurulum ayrıntıları ve geçersiz kılma ayarları |
| [Ajan kapsamı](https://www.rtk-ai.app/docs/resources/agent-coverage/) | Her ajanın kanca API'sinin RTK'ye sağladığı olanaklar |
| [RTK'nin optimize ettikleri](https://www.rtk-ai.app/docs/resources/what-rtk-covers/) | Her komut ve filtresi |
| [Yapılandırma](https://www.rtk-ai.app/docs/getting-started/configuration/) | `config.toml`, ortam değişkenleri ve kurtarma |
| [Token tasarrufu analizleri](https://www.rtk-ai.app/docs/analytics/gain/) | `rtk gain` hakkında ayrıntılar |
| [İşlem hatları](https://www.rtk-ai.app/docs/pipelines/overview/) | Motor, `pipeline.toml`, kurallar, değerlendiriciler, görevler ve paylaşım |
| [RTK Proxy](https://www.rtk-ai.app/docs/proxy/overview/) | Arka plan hizmetinin kurulumu, sıkıştırma ve ayarlar |
| [Sürümler ve lisanslama](https://www.rtk-ai.app/docs/resources/editions/) | Her indirmenin içeriği |
| [Telemetri ve gizlilik](https://www.rtk-ai.app/docs/resources/telemetry/) | Toplanan veriler, izin verme ve GDPR haklarınız |
| [Sorun giderme](https://www.rtk-ai.app/docs/resources/troubleshooting/) | Yaygın sorunlar ve istem önbelleği soruları |

Depo belgeleri: [engine/README.md](engine/README.md) • [proxy/README.md](proxy/README.md) • [Mimari](docs/contributing/ARCHITECTURE.md) • [Katkıda bulunma](CONTRIBUTING.md) • [Güvenlik](SECURITY.md)

RTK **komut veya dosya içeriği toplamaz**. Telemetri anonimdir ve **varsayılan olarak kapalıdır**; `rtk telemetry enable` komutuyla açıkça izin vermediğiniz sürece hiçbir veri gönderilmez (GDPR Madde 6 ve 7). Ayrıntılar: [Telemetri ve gizlilik](https://www.rtk-ai.app/docs/resources/telemetry/).

## Sürümler ve lisans

RTK üç indirme seçeneği sunar. İki `rtk` sürümü de **aynı adlı** bir ikili dosya kurar; kancalar, betikler ve ajan yapılandırması her ikisinde de değişmeden çalışır. Bu nedenle birlikte kurulamazlar. Diğerini kurmadan önce birini kaldırın.

| İndirme | Lisans | İçerik |
|---|---|---|
| `rtk-<target>` | Apache-2.0 + BUSL-1.1 | Kanca çekirdeği, tüm komut filtreleri **ve** işlem hattı motoru |
| `rtk-oss-<target>` | Yalnızca Apache-2.0 | Kanca çekirdeği ve tüm komut filtreleri; motor yok |
| `rtk-proxy-<target>` | BUSL-1.1 | RTK Proxy hizmeti; `rtk` sürümleriyle birlikte sunulmaz; arka plan hizmetini kurduğunuzda `rtk init -g` indirir |

**Üretimde kullanım ücretsizdir**; motor ve hizmet de buna dâhildir. BUSL lisansı, RTK'yi veya türevini üçüncü taraflara ticari ürün ya da hizmet olarak sunmayı kapsamaz. Bu kullanım için **contact@rtk-ai.app** adresine yazın.

```bash
curl -fsSL .../install.sh | RTK_EDITION=oss sh    # Apache-2.0 sürümü
brew install rtk-ai/tap/rtk-oss
```

<details>
<summary>Lisans sınırlarının açıklaması</summary>

```mermaid
flowchart TD
    agent["Kodlama ajanınız"]

    subgraph editions["Birini seçin; ikisi de rtk adlı ikili dosyayı kurar"]
        direction LR
        full["<b>rtk</b><br/>Apache-2.0 + BUSL-1.1<br/>kancalar • filtreler • motor"]
        oss["<b>rtk-oss</b><br/>Yalnızca Apache-2.0<br/>kancalar • filtreler"]
    end

    proxy["<b>rtk-proxy</b><br/>BUSL-1.1<br/>API trafiğini sıkıştırır"]

    agent -->|"komut çıktısı"| full
    agent -->|"komut çıktısı"| oss
    agent -.->|"API trafiği"| proxy

    classDef apache stroke:#2da44e,stroke-width:2px,fill:none
    classDef busl stroke:#0969da,stroke-width:2px,fill:none
    classDef mixed stroke:#8250df,stroke-width:2px,fill:none
    classDef plain stroke:#8c959f,stroke-width:1px,fill:none
    class full mixed
    class oss apache
    class proxy busl
    class agent plain
    style editions fill:none,stroke:#d0d7de,stroke-dasharray:4 4
```

`rtk` komut satırı aracı **Apache-2.0** lisanslıdır; [LICENSE](LICENSE) dosyasına bakın. Farklı lisanslı bir bileşeni de bağlar: `rtk-engine` (`engine/`) kaynak kodu erişilebilir **BUSL-1.1** lisanslıdır; [engine/LICENSE](engine/LICENSE) dosyasına bakın. Ek Kullanım İzni, motorun `rtk` ikili dosyasının parçası olarak üretimde kullanılmasına izin verir; dolayısıyla `rtk` çalıştırmak kapsamdadır. Motoru tek başına veya başka bir ürün içinde kullanmak Değişiklik Tarihi'ne kadar kapsam dışındadır. `rtk-proxy` hizmeti (`proxy/`) aynı koşullarda **BUSL-1.1** lisanslıdır ve lisans dosyasıyla ayrı arşivde sunulur; `rtk` bu hizmeti bağlamaz.

</details>

> Apache-2.0 sürümünde nelerin bulunmadığı ve lisans sınırlarının açıklaması: [Sürümler ve lisanslama](https://www.rtk-ai.app/docs/resources/editions/)

## Topluluk

### Çekirdek ekip

- **Patrick Szymkowiak** - Kurucu ([GitHub](https://github.com/pszymkowiak), [LinkedIn](https://www.linkedin.com/in/patrick-szymkowiak/))
- **Florian Bruniaux** - Çekirdek katkıcı ([GitHub](https://github.com/FlorianBruniaux), [LinkedIn](https://www.linkedin.com/in/florian-bruniaux-43408b83/))
- **Adrien Eppling** - Çekirdek katkıcı ([GitHub](https://github.com/aeppling), [LinkedIn](https://www.linkedin.com/in/adrien-eppling/))
- **Nicolas Le Cam** - Çekirdek katkıcı ([GitHub](https://github.com/kush), [LinkedIn](https://www.linkedin.com/in/nicolas-le-cam-386387160/))
- **Takayuki Maeda** - Çekirdek katkıcı ([GitHub](https://github.com/TaKO8Ki), [LinkedIn](https://www.linkedin.com/in/tako8ki/))

### Katkıda bulunun

Katkılarınızı bekliyoruz: yeni filtreler, düzeltmeler veya `rtk pipeline share publish` komutuyla yayımlayacağınız işlem hatları. Önce [CONTRIBUTING.md](CONTRIBUTING.md) dosyasını okuyun; ardından [GitHub](https://github.com/rtk-ai/rtk) üzerinde bir sorun veya PR açın.

Topluluğa [Discord](https://discord.gg/RySmvNF5kF) üzerinden katılın.

### Sorumluluk reddi

[DISCLAIMER.md](DISCLAIMER.md) dosyasına bakın.
