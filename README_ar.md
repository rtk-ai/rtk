<p align="center">
  <img src=".github/assets/rtk-banner.png" alt="RTK — Rust Token Killer. Fewer tokens, more possibilities.">
</p>

<p align="center">
  <strong>محرك خفض التكاليف لوكلاء البرمجة بالذكاء الاصطناعي.</strong>
  <br>
  ثبّته وانسَه، ثم امضِ مع المسارات (pipelines) إلى أبعد ما تريد.
</p>

<p align="center">
  <a href="https://github.com/rtk-ai/rtk/actions"><img src="https://github.com/rtk-ai/rtk/workflows/Security%20Check/badge.svg" alt="CI"></a>
  <a href="https://github.com/rtk-ai/rtk/releases"><img src="https://img.shields.io/github/v/release/rtk-ai/rtk" alt="Release"></a>
  <a href="#editions-and-licence"><img src="https://img.shields.io/badge/license-Apache--2.0%20%2B%20BUSL--1.1-blue.svg" alt="License: Apache-2.0 and BUSL-1.1"></a>
  <a href="https://discord.gg/RySmvNF5kF"><img src="https://img.shields.io/discord/1470188214710046894?label=Discord&logo=discord" alt="Discord"></a>
  <a href="https://formulae.brew.sh/formula/rtk"><img src="https://img.shields.io/homebrew/v/rtk" alt="Homebrew"></a>
</p>

<p align="center">
 <a href="https://www.star-history.com/rtk-ai/rtk">
  <picture><source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/badge?repo=rtk-ai/rtk&type=rank&theme=dark" /><source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/badge?repo=rtk-ai/rtk&type=rank" /><img alt="Star History Rank" src="https://api.star-history.com/badge?repo=rtk-ai/rtk&type=rank" /></picture> <picture><source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/badge?repo=rtk-ai/rtk&type=trending&theme=dark" /><source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/badge?repo=rtk-ai/rtk&type=trending" /><img alt="GitHub Trending Repository of the Day" src="https://api.star-history.com/badge?repo=rtk-ai/rtk&type=trending" /></picture>
 </a>
</p>

<p align="center">
  <img src=".github/assets/companies.png" alt="Starred by developers at Microsoft, Google, Amazon, Meta, Apple, NVIDIA, IBM, Tencent, ByteDance, Alibaba, Shopify, Datadog, SAP, Adobe, Intel, Samsung, Bosch, Cisco, JPMorgan Chase, Oracle, Netflix, Toyota, Salesforce, Siemens, Accenture, Uber, Spotify, and more companies">
</p>

<p align="center">
  <a href="#install--forget">تثبيت</a> &bull;
  <a href="https://www.rtk-ai.app/pipelines/">المسارات</a> &bull;
  <a href="https://www.rtk-ai.app/docs/">التوثيق</a> &bull;
  <a href="https://www.rtk-ai.app">الموقع</a> &bull;
  <a href="https://pro.rtk-ai.app">RTK Pro</a> &bull;
  <a href="https://discord.gg/RySmvNF5kF">Discord</a>
</p>

<p align="center">
  <a href="README.md">English</a> &bull;
  <a href="README_fr.md">Francais</a> &bull;
  <a href="README_zh.md">中文</a> &bull;
  <a href="README_ja.md">日本語</a> &bull;
  <a href="README_ko.md">한국어</a> &bull;
  <a href="README_es.md">Espanol</a> &bull;
  <a href="README_pt.md">Português</a> &bull;
  <a href="README_ar.md">العربية</a>
</p>

<br>

<div dir="rtl">

> هذه ترجمة لملف [README.md](README.md) الإنجليزي وقد تتأخر عنه. عند أي اختلاف، النسخة الإنجليزية هي المعتمدة.

**① ثبّته وانسَه: مخرجات أوامر أقل بنسبة تصل إلى 90%.**
تُضغط مخرجات تشغيل الاختبارات والفروقات (diffs) والسجلات وعمليات البناء قبل أن يقرأها وكيلك. يدعم RTK أوامر التطوير الشائعة، وبأقل من 25 ms لكل أمر، وبلا إعدادات، ولا يتغير شيء في طريقة عملك. يُظهر `rtk gain` ما وفّرته.

**② امضِ أبعد مع المسارات، إلى الحد الذي تريده.**
أسند القراءات الثقيلة إلى نموذج أرخص، واضغط ما هو أكثر من أوامر bash، ونظّف حركة الـ API دون إفساد ذاكرة التخزين المؤقت للموجّهات (prompt cache). ملف واحد لا يرتبط بوكيل معيّن: ابدأ من مسار مدمج، أو ثبّت مسارًا شاركه غيرك، أو اكتب مسارك وشاركه.
بنى المجتمع ضاغط bash، وهو الآن يبني المسارات: اطّلع على المسارات المُدرجة ونتائج التوفير التي قاسها مؤلفوها في [صفحة المسارات](https://www.rtk-ai.app/pipelines/).

**وكلاء عبر الشركة بأكملها؟** [RTK Pro](https://pro.rtk-ai.app) هو طبقة التحكم في كل وكيل ذكاء اصطناعي: بوابة واحدة لكل استدعاء للذكاء الاصطناعي، والتكاليف، والأسرار والبيانات الشخصية، والسياسات، وكتالوج الفريق، والتدقيق. [اكتشف RTK Pro ↓](#agents-across-the-whole-company-know-what-they-cost-what-they-touch-and-who-ran-what)

<p align="center">
  <img src=".github/assets/demo.gif" alt="A real terminal session, sped up. rtk init -g registers the hook. claude -p is asked to run the test suite and answers that 3 of 281 tests fail, naming each one with its assertion. rtk gain then shows 2 commands, 3.4K tokens saved, 93.3%: rtk cargo test at 94.2% and rtk ls at 82.3%.">
</p>

<br>

---

<br>

<a id="install--forget"></a>

## ثبّته وانسَه

**macOS، وLinux مع Homebrew**

</div>

```bash
brew install rtk
```

<div dir="rtl">

**Windows، مع winget**

</div>

```bash
winget install rtk-ai.rtk
```

<div dir="rtl">

**Linux أو macOS أو WSL أو Git Bash على Windows، مع النص البرمجي للتثبيت**

</div>

```bash
curl -fsSL https://raw.githubusercontent.com/rtk-ai/rtk/refs/heads/master/install.sh | sh
```

<div dir="rtl">

**ثم اربطه بوكيلك**

</div>

```bash
rtk init -g                      # قائمة: اختر وكلاءك، ثم اختر مسارًا
rtk init -g --agent claude       # أو اضبط وكيلًا واحدًا مباشرة بلا قائمة (انظر "يعمل في وكيلك")
```

<div dir="rtl">

أعد تشغيل وكيلك. هذا كل شيء: عندما يشغّل `git status`، يشغّل RTK `rtk git status` ويقرأ الوكيل ملخصًا من 3 أسطر بدلًا من 40 سطرًا. لا شيء لتتعلمه، ولا شيء تستدعيه، وترقية RTK لا تغيّر هذا أبدًا.

> يوجد مشروع آخر باسم "rtk" على crates.io. تأكد من أن لديك هذا المشروع: يجب أن يُظهر `rtk gain` لوحة التوفير، وليس "command not found".
>
> Cargo، والملفات التنفيذية الجاهزة، وWindows الأصلي، وWSL، وإزالة التثبيت: **[دليل التثبيت](https://www.rtk-ai.app/docs/getting-started/installation/)** · الإعداد لكل وكيل و`--dry-run`: **[البدء السريع](https://www.rtk-ai.app/docs/getting-started/quick-start/)**

<br>

## قِس التوفير: `rtk gain`

يُحصى كل أمر يتعامل معه RTK على جهازك. وأمر واحد يعرض ما وفّره، اليوم ومنذ تثبيته.

</div>

```bash
rtk gain                        # إحصاءات موجزة
rtk gain --graph                # رسم بياني ASCII (آخر 30 يومًا)
rtk gain --history              # سجل الأوامر الأخيرة
rtk gain --daily                # تفصيل يومي
rtk gain --all --format json    # تصدير JSON للوحات التحكم

rtk discover                    # ابحث عن فرص توفير فائتة
rtk discover --all --since 7    # كل المشاريع، آخر 7 أيام

rtk session                     # اعرض مدى استخدام RTK في الجلسات الأخيرة
```

<div dir="rtl">

**ما تعنيه الأرقام.** يقلّص الضاغط **مخرجات الأوامر** التي يقرؤها الوكيل، وهي جزء من رموز الإدخال (input tokens)، وهذه بدورها جزء من الفاتورة: خفض بنسبة 90% في مخرجات الأوامر لا يعني خفضًا بنسبة 90% في التكلفة. تُقدَّر أعداد الرموز بالقيمة `bytes / 4`، لذا فالنسب موثوقة أما الأرقام المطلقة فتقريبية.

بعد أسبوع من البيانات، يُنهي `rtk gain` مخرجاته بسطر واحد عن RTK Pro، مرة واحدة في اليوم على الأكثر وفي الطرفية فقط. ويُعطّله الإعداد `pro_hint = false` تحت `[display]` في `config.toml`.

> شرح كامل: [كيف تعمل وفورات RTK](docs/guide/resources/savings-explained.md) · الإسناد ولوحة المتابعة المباشرة وصيغ التصدير: **[تحليلات وفورات الرموز](https://www.rtk-ai.app/docs/analytics/gain/)**

<br>

## جاهز فور التثبيت: ضاغط bash

الجزء الذي اشتهر به RTK. بناه المجتمع، وكُتب على مخرجات أوامر حقيقية، ولا يُعتمد أي مرشّح (filter) إلا إذا قلّص المخرجات بنسبة 20% على الأقل.

<p align="center">
  <img src=".github/assets/before-after.png" alt="cargo test on a 48-test crate: 71 lines of raw output on the left; on the right, the 11 lines the agent reads with rtk: the failing test's panic, assertion and location, the pass/fail summary, and an rtk recall line to get the full output back">
</p>

| العملية | ما يقرؤه الوكيل |
|-----------|----------------------|
| `cargo test` / `npm test` / `pytest` / `go test` | الاختبارات الفاشلة فقط مع تأكيداتها (assertions)؛ أما الناجحة فتُختصر في عدد |
| `git status` / `git diff` / `git log` | حالة مختصرة، وسياق فروقات أقل، وسطر واحد لكل إيداع (commit) |
| `git add/commit/push` | سطر تأكيد بدلًا من مخرجات التقدّم |
| `ls` / `tree` / `grep` / `rg` | أشجار مع الأعداد، ونتائج مجمّعة حسب الملف، واقتطاع الأسطر الطويلة |
| `ruff check` / `eslint` / `cargo clippy` | مجمّعة حسب القاعدة والملف |
| `docker ps` / `kubectl` | الحقول الأساسية فقط |

أوامر عبر Git، GitHub CLI، Cargo/Rust، JavaScript (npm, pnpm, vitest, jest, tsc, Next.js, Angular, Playwright, Prisma)، Python (ruff, pytest, mypy, pip)، Go (go test, golangci-lint)، Ruby، .NET، JVM (Gradle, Maven)، PHP، Docker، Kubernetes، AWS، Terraform، وأدوات الملفات والبحث المدمجة. كل أمر ومرشّحه: **[ما يحسّنه RTK](https://www.rtk-ai.app/docs/resources/what-rtk-covers/)**

**ثلاثة وعود**

- **لا يعطّل أبدًا.** إذا فشل مرشّح تحصل على المخرجات الخام، ويُمرَّر رمز خروج (exit code) الأمر كما هو.
- **لا أسوأ أبدًا.** لا يطبع RTK أكثر مما طبعه الأمر.
- **لا شيء مخفي.** المخرجات المقتطعة تشير إلى مكان النسخة الكاملة، و`rtk bypass` يشغّل أي أمر دون ترشيح، مع احتسابه في `rtk gain`:

</div>

```bash
rtk bypass git log --oneline -20        # سجل git كامل، دون اقتطاع
rtk bypass npm install express          # مخرجات npm خام
```

<div dir="rtl">

يعيد الخطّاف (hook) كتابة أوامر shell. أما الأدوات المدمجة مثل `Read` و`Grep` و`Glob` فتمرّ دون تغيير في الإعداد الافتراضي؛ وفي Claude Code يضغطها مسارٌ أيضًا (انظر [المسارات](#want-to-go-further-pipelines) أدناه).

> **هل يُفسد RTK ذاكرة التخزين المؤقت للموجّهات (prompt cache)؟** لا: تُرشَّح المخرجات مرة واحدة، قبل أن تدخل المحادثة. [تفاصيل](docs/guide/resources/troubleshooting.md#does-rtk-break-claudes-prompt-cache).

<br>

<a id="want-to-go-further-pipelines"></a>

## تريد المزيد؟ المسارات.

في الإعداد الافتراضي، يضغط RTK مخرجات الأوامر ويكتفي بذلك. والمسار هو طريقتك لطلب المزيد: ملف صغير يخبر RTK بما يفعله بما يقرؤه وكيلك وما يرسله. بلا ملف لا يعمل إلا الضاغط المذكور أعلاه؛ والمسار يضيف شيئًا واحدًا في كل مرة، ويمكنك إزالته.

<p align="center">
  <img src=".github/assets/go-further.png" alt="Four things a pipeline turns on, one line each: less command output (on by default, up to 90% less); every tool compressed, not just the shell (Claude Code); big files read by a cheaper model you choose (Claude Code, your API key); clean API traffic through the optional proxy. Below: install a pipeline someone shared or share yours">
</p>

**ما يفعّله الناس أولًا**

- **اضغط كل ما يقرؤه الوكيل**، لا مخرجات shell فقط: نتائج grep، وصفحات الويب، وملفات القفل (lockfiles)، وأي مخرجات ليس لها مرشّح في RTK (Claude Code).
- **أسند قراءة الملفات الكبيرة إلى نموذج أرخص** تختاره. فلا يدخل الملف سياق وكيلك أبدًا (Claude Code، بمفتاح API الخاص بك).
- **نظّف حركة الـ API** التي يعيد وكيلك إرسالها في كل دورة، مع بقاء ذاكرة التخزين المؤقت للموجّهات سليمة (عبر الوسيط (proxy) الاختياري، أدناه).
- **اجعل الوكيل يكتب أقل**: نص موجز، مع إبقاء الكود ومسارات الملفات والأوامر والأخطاء كاملة (كل الوكلاء).

كل هذه مسارات مدمجة، يكفي سطر واحد لتفعيل أي منها. **[rtk-ai.app/pipelines](https://www.rtk-ai.app/pipelines/)** يعرضها بجانب المسارات التي يشاركها المجتمع، ولكل منها ما وفّره وكيف قيس ذلك. وتثبيت أي منها أمر واحد:

</div>

```bash
rtk pipeline add github:user/repo        # افحص مسارًا مُشارَكًا وثبّته
```

<div dir="rtl">

يستطيع المسار إعادة كتابة الأوامر وإرسال المحتوى إلى النماذج التي يصرّح بها، لذا اقرأ ملفه قبل تثبيته. يُكتب المسار مرة واحدة ويعمل في كل وكيل يدعمه RTK، بالقدر الذي تسمح به خطّافات ذلك الوكيل: **[تغطية الوكلاء](https://www.rtk-ai.app/docs/resources/agent-coverage/)** تبيّن ما يعمل وأين.

> ابدأ هنا: **[المسارات](https://www.rtk-ai.app/docs/pipelines/overview/)** · شرح المسارات المدمجة: **[المسارات المرجعية](https://www.rtk-ai.app/docs/pipelines/reference-pipelines/)** · اكتب مسارك وشاركه: **[كتابة مسار](https://www.rtk-ai.app/docs/pipelines/writing-pipelines/)**، **[أوامر المسارات](https://www.rtk-ai.app/docs/pipelines/commands/)**

### وسيط RTK (اختياري)

تشغّل الخدمة الخلفية (daemon) `rtk-proxy` المسارَ نفسه على **حركة API مزوّد النموذج (provider API)** الخاصة بوكيلك: فهي تحذف البايتات التي لم يحتجها أي نموذج قط دون إفساد ذاكرة التخزين المؤقت للموجّهات، وتنقل الاستدعاءات التي يوجّهها مسارك إلى نماذج أرخص باستخدام بيانات الاعتماد (credential) التي يرسلها وكيلك أصلًا، فتظهر في `rtk gain`. يعرض عليك `rtk init -g` إعدادها، ويُنزّل `rtk-proxy` إن لم يكن مثبّتًا بعد؛ ويشغّلها `rtk claude` ثم يشغّل Claude عبرها دون أي إعداد.

</div>

```bash
rtk claude              # يشغّل الخدمة الخلفية عند الحاجة، ثم يشغّل Claude عبرها
rtk llm-proxy status    # هل يعمل؟
rtk gain                # التوفير وترشيح الأوامر والوسيط جنبًا إلى جنب
```

<div dir="rtl">

ملف تنفيذي منفصل، وترخيص منفصل (BUSL-1.1)، وأرشيف خاص به `rtk-proxy-<target>`: لا يرتبط به `rtk` أبدًا، ويُنزّل `rtk init -g` النسخة المطابقة لإصدار rtk لديك مع التحقق من المجموع الاختباري (checksum)، عندما تجيب بنعم عن الخدمة الخلفية. وهو ليس مثل `rtk bypass` الذي يشغّل أمرًا محليًا واحدًا دون ترشيح.

> الإعداد والأوامر الفرعية: **[وسيط RTK](https://www.rtk-ai.app/docs/proxy/overview/)** · ما الذي يضغطه: **[ما يضغطه الوسيط](https://www.rtk-ai.app/docs/proxy/compression/)** · الإعدادات ونقاط النهاية: **[إعدادات الوسيط](https://www.rtk-ai.app/docs/proxy/configuration/)**

<br>

---

<br>

<a id="agents-across-the-whole-company-know-what-they-cost-what-they-touch-and-who-ran-what"></a>

## وكلاء في الشركة كلها؟ اعرف كم تكلّف، وما الذي تصل إليه، ومن شغّل ماذا.

<a href="https://pro.rtk-ai.app">
  <img src=".github/assets/rtk-pro.png" alt="RTK Pro: توسيع نطاق وكلاء الذكاء الاصطناعي مع الحفاظ على السيطرة. طبقة التحكم لكل وكيل ذكاء اصطناعي في شركتك. البوابة: كل استدعاء للذكاء الاصطناعي في مكان واحد، بغض النظر عن المزوِّد؛ الإنفاق حسب الفريق والشخص والنموذج؛ ميزانيات تحذّر ثم توقف. الدرع: إخفاء الأسرار والبيانات الشخصية قبل أن يراها أي نموذج. السياسات: إيقاف الأوامر الخطرة قبل تنفيذها. كتالوج الفريق: المهارات، وخوادم MCP، والمسارات، مخصّصة لكل فريق ومشروع. التدقيق: من فعل ماذا، وهل كان مسموحًا به، كل إجراء مسجّل. يعمل على جهاز كل مطوّر، لا تغادر أي قيمة سرية الجهاز، وتبقى أداة سطر الأوامر مجانية ومفتوحة المصدر.">
</a>

يعمل RTK على جهاز كل مطوّر، ويربط **[RTK Pro](https://pro.rtk-ai.app)** بين هذه الأجهزة في طبقة تحكم واحدة للشركة كلها:

- **البوابة.** يمر كل استدعاء للذكاء الاصطناعي عبر مكان واحد، بغض النظر عن المزوِّد الذي يستخدمه كل فريق.
- **التحكم في التكلفة.** الإنفاق حسب الفريق والشخص والنموذج. اكتشاف الهدر وإزالته. ميزانيات تحذّر ثم توقف.
- **الدرع.** إخفاء الأسرار والبيانات الشخصية قبل أن يراها أي نموذج.
- **السياسات.** إيقاف الأوامر الخطرة قبل تنفيذها.
- **كتالوج الفريق.** المهارات، وخوادم MCP، والمسارات، مخصّصة لكل فريق ومشروع.
- **سجل التدقيق.** من فعل ماذا، وهل كان مسموحًا به.

لا يتغير شيء بالنسبة إلى المطوّر. لا تغادر أي قيمة سرية الجهاز أبدًا. وتبقى أداة سطر الأوامر مجانية ومفتوحة المصدر.

| **أنت فقط؟** | **فريقك، أو الشركة بأكملها؟** |
|---|---|
| باقة **Dev**: ضوابط حماية وتحليلات لمطوّر واحد. لوحة متابعة خاصة بك للإنفاق حسب المشروع والنموذج، والدرع والسياسات على جهازك، دون أي إدارة. | **Teams** و**Business** و**Enterprise**: طبقة التحكم الكاملة لكل مطوّر، مع SSO وسجل التدقيق، على مستوى المؤسسة كلها، وصولًا إلى النشر داخل مقرّك (on-premises) واتفاقية مستوى خدمة (SLA) مخصّصة. |
| [الباقات وما تتضمنه كل منها →](https://pro.rtk-ai.app/pricing) | [اعرف قيمتها لفريقك →](https://pro.rtk-ai.app/pricing) · [تواصل معنا →](https://pro.rtk-ai.app/contact) |

<br>

---

<br>

## يعمل في وكيلك

يدعم RTK أدوات البرمجة بالذكاء الاصطناعي المذكورة في الجدول أدناه. مع **خطّاف (hook)** أو **إضافة (plugin)** يثبّته `rtk init` فيصبح الضغط تلقائيًا. ومع **ملف قواعد** يطلب RTK من النموذج أن يفضّل أوامر `rtk` بدلًا من ذلك.

في الطرفية، يعرض `rtk init -g` قائمة بالوكلاء التي يمكنه إعدادها لحساب مستخدمك، مع تحديد الموجود منها على حاسوبك مسبقًا، فيمكنك إعداد عدة وكلاء في وقت واحد. يضبط كل سطر أدناه وكيلًا واحدًا مباشرة، وهو ما تستخدمه أيضًا النصوص البرمجية ومهام CI.

| الأداة | التثبيت | الطريقة |
|------|---------|-----|
| **Claude Code** | `rtk init -g --agent claude` | خطّاف |
| **GitHub Copilot** (VS Code, CLI) | `rtk init -g --copilot` | خطّاف |
| **Cursor** | `rtk init -g --agent cursor` | خطّاف |
| **Gemini CLI** | `rtk init -g --gemini` | خطّاف |
| **Codex** | `rtk init -g --codex` | خطّاف |
| **Mistral Vibe** | `rtk init -g --agent vibe` | خطّاف |
| **Factory Droid** | `rtk init -g --agent droid` | خطّاف |
| **Trae** | `rtk init --agent trae` (أو `-g`) | خطّاف |
| **OpenCode** (1.18.29+) | `rtk init -g --opencode` | إضافة |
| **OpenClaw** | `openclaw plugins install ./openclaw` | إضافة |
| **Pi** / **Oh My Pi** | `rtk init -g --agent pi` / `--agent omp` | إضافة |
| **Hermes** | `rtk init --agent hermes` | إضافة |
| **Windsurf** | `rtk init -g --agent windsurf` | ملف قواعد |
| **Cline / Roo Code** | `rtk init --agent cline` | ملف قواعد |
| **Kilo Code** | `rtk init --agent kilocode` | ملف قواعد |
| **Google Antigravity** | `rtk init --agent antigravity` (أو `-g`) | ملف قواعد |
| **Kimi AI** | `rtk init --agent kimi` | ملف قواعد |

الإعداد لكل وكيل، وما تسمح به واجهة الخطّافات (hook API) في كل منها، وأدوات التجاوز (override): **[الوكلاء المدعومون](https://www.rtk-ai.app/docs/getting-started/supported-agents/)** · **[تغطية الوكلاء](https://www.rtk-ai.app/docs/resources/agent-coverage/)**

<br>

## التوثيق

**[rtk-ai.app/docs](https://www.rtk-ai.app/docs/)** هو دليل المستخدم الكامل.

| | |
|---|---|
| [التثبيت](https://www.rtk-ai.app/docs/getting-started/installation/) | كل طرق التثبيت، وWindows، وWSL، وإزالة التثبيت |
| [البدء السريع](https://www.rtk-ai.app/docs/getting-started/quick-start/) | الإعداد لكل وكيل، و`--dry-run`، وأول توفير |
| [الوكلاء المدعومون](https://www.rtk-ai.app/docs/getting-started/supported-agents/) | تفاصيل الإعداد، وأدوات التجاوز (override)، والتراجع التدريجي (degradation) |
| [تغطية الوكلاء](https://www.rtk-ai.app/docs/resources/agent-coverage/) | ما تتيحه واجهة الخطّافات (hook API) لكل وكيل لـ RTK أن يفعله |
| [ما يحسّنه RTK](https://www.rtk-ai.app/docs/resources/what-rtk-covers/) | كل أمر ومرشّحه |
| [الإعدادات](https://www.rtk-ai.app/docs/getting-started/configuration/) | `config.toml`، ومتغيرات البيئة، واستعادة المخرجات الكاملة (recall) |
| [تحليلات توفير الرموز](https://www.rtk-ai.app/docs/analytics/gain/) | `rtk gain` بالكامل |
| [المسارات](https://www.rtk-ai.app/docs/pipelines/overview/) | المحرك: `pipeline.toml`، والقواعد، والمُحكِّمون (judges)، والمهام، والمشاركة |
| [وسيط RTK](https://www.rtk-ai.app/docs/proxy/overview/) | الخدمة الخلفية: الإعداد، وما تضغطه، والضبط |
| [الإصدارات والترخيص](https://www.rtk-ai.app/docs/resources/editions/) | ما يحتويه كل تنزيل |
| [القياس عن بُعد والخصوصية](https://www.rtk-ai.app/docs/resources/telemetry/) | ما يُجمع، وكيف توافق على تفعيله، وحقوقك بموجب GDPR |
| [استكشاف الأخطاء وإصلاحها](https://www.rtk-ai.app/docs/resources/troubleshooting/) | مشكلات شائعة، وأسئلة عن ذاكرة التخزين المؤقت للموجّهات |

مراجع في المستودع: [engine/README.md](engine/README.md) · [proxy/README.md](proxy/README.md) · [ARCHITECTURE.md](docs/contributing/ARCHITECTURE.md) · [CONTRIBUTING.md](CONTRIBUTING.md) · [SECURITY.md](SECURITY.md)

لا يجمع RTK **أي محتوى من الأوامر ولا من الملفات**. القياس عن بُعد (telemetry) مجهول الهوية و**معطّل افتراضيًا**، فلا يُرسل شيئًا حتى توافق صراحةً على تفعيله (المادتان 6 و7 من GDPR) عبر `rtk telemetry enable`، وهو موثّق في [القياس عن بُعد والخصوصية](https://www.rtk-ai.app/docs/resources/telemetry/).

> هذه الفقرة ترجمة للتوضيح فقط. النص المعتمد بشأن القياس عن بُعد والموافقة عليه هو [النص الإنجليزي](README.md#documentation).

<br>

<a id="editions-and-licence"></a>

## الإصدارات والترخيص

> هذا القسم ترجمة للتوضيح فقط وليس نصًا قانونيًا. المعتمد هو [القسم الإنجليزي](README.md#editions-and-licence) ونصوص التراخيص [LICENSE](LICENSE) و[engine/LICENSE](engine/LICENSE) و[proxy/LICENSE](proxy/LICENSE).

يُوزَّع RTK في ثلاثة تنزيلات. يثبّت إصدارا `rtk` ملفًا تنفيذيًا **بالاسم نفسه** (تعمل الخطّافات والنصوص البرمجية وإعدادات الوكلاء دون تغيير في كليهما)، لذا لا يمكن تثبيتهما معًا. أزل أحدهما قبل تثبيت الآخر.

| التنزيل | الترخيص | يحتوي على |
|---|---|---|
| `rtk-<target>` | Apache-2.0 + BUSL-1.1 | نواة الخطّافات، وكل مرشّحات الأوامر، **و**محرك المسارات |
| `rtk-oss-<target>` | Apache-2.0 فقط | نواة الخطّافات وكل مرشّحات الأوامر. دون المحرك. |
| `rtk-proxy-<target>` | BUSL-1.1 | الخدمة الخلفية RTK Proxy. لا تُضمَّن أبدًا في أي من إصداري `rtk`؛ ويُنزّلها `rtk init -g` عند إعدادك لها. |

**الاستخدام في بيئة الإنتاج مجاني**، بما في ذلك المحرك والخدمة الخلفية. أما ما لا تشمله منحة الاستخدام في ترخيص BUSL فهو تقديم RTK أو عمل مشتق منه لأطراف ثالثة منتجًا تجاريًا أو خدمةً تجارية؛ ولهذا الغرض تواصل مع **contact@rtk-ai.app**.

</div>

```bash
curl -fsSL .../install.sh | RTK_EDITION=oss sh    # إصدار Apache-2.0
brew install rtk-ai/tap/rtk-oss
```

<details dir="rtl">
<summary>أين تقع حدود الترخيص</summary>

```mermaid
flowchart TD
    agent["Your coding agent"]

    subgraph editions["Pick one · both install a binary named rtk"]
        direction LR
        full["<b>rtk</b><br/>Apache-2.0 + BUSL-1.1<br/>hooks · filters · engine"]
        oss["<b>rtk-oss</b><br/>Apache-2.0 only<br/>hooks · filters"]
    end

    proxy["<b>rtk-proxy</b><br/>BUSL-1.1<br/>compresses API traffic"]

    agent -->|"command output"| full
    agent -->|"command output"| oss
    agent -.->|"API traffic"| proxy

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

<div dir="rtl">

أداة سطر الأوامر `rtk` مرخّصة بـ **Apache-2.0**؛ انظر [LICENSE](LICENSE). وهي ترتبط بمكوّن واحد بترخيص مختلف: `rtk-engine` (`engine/`) مرخّص بـ **BUSL-1.1**، ومصدره متاح للاطلاع (source-available): انظر [engine/LICENSE](engine/LICENSE). يسمح منح الاستخدام الإضافي (Additional Use Grant) في ترخيصه باستخدامه في بيئة الإنتاج بوصفه جزءًا من الملف التنفيذي `rtk`، لذا فتشغيل `rtk` مشمول؛ أما استخدام المحرك وحده، أو داخل منتج آخر، فغير مشمول حتى تاريخ التغيير (Change Date). والخدمة الخلفية `rtk-proxy` (`proxy/`) مرخّصة بـ **BUSL-1.1** بالشروط نفسها، وتُوزَّع في أرشيف خاص بها مع ترخيصها، و`rtk` لا يرتبط بها أبدًا.

</div>

</details>

<div dir="rtl">

> ما يُستبعد من إصدار Apache-2.0 وأين تقع حدود الترخيص: **[الإصدارات والترخيص](https://www.rtk-ai.app/docs/resources/editions/)**

<br>

---

<br>

## المجتمع

<a href="https://www.star-history.com/?repos=rtk-ai%2Frtk&type=date&legend=top-left">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=rtk-ai/rtk&type=date&theme=dark&legend=top-left" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=rtk-ai/rtk&type=date&legend=top-left" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=rtk-ai/rtk&type=date&legend=top-left" />
 </picture>
</a>

<a href="https://starmapper.bruniaux.com/rtk-ai/rtk">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://starmapper.bruniaux.com/api/map-image/rtk-ai/rtk?theme=dark" />
    <source media="(prefers-color-scheme: light)" srcset="https://starmapper.bruniaux.com/api/map-image/rtk-ai/rtk?theme=light" />
    <img alt="StarMapper" src="https://starmapper.bruniaux.com/api/map-image/rtk-ai/rtk" />
  </picture>
</a>

### الفريق الأساسي

- **Patrick Szymkowiak** — المؤسس
  [GitHub](https://github.com/pszymkowiak) · [LinkedIn](https://www.linkedin.com/in/patrick-szymkowiak/)
- **Florian Bruniaux** — مساهم أساسي
  [GitHub](https://github.com/FlorianBruniaux) · [LinkedIn](https://www.linkedin.com/in/florian-bruniaux-43408b83/)
- **Adrien Eppling** — مساهم أساسي
  [GitHub](https://github.com/aeppling) · [LinkedIn](https://www.linkedin.com/in/adrien-eppling/)
- **Nicolas Le Cam** — مساهم أساسي
  [Github](https://github.com/kush) · [LinkedIn](https://www.linkedin.com/in/nicolas-le-cam-386387160/)
- **Takayuki Maeda** — مساهم أساسي
  [GitHub](https://github.com/TaKO8Ki) · [LinkedIn](https://www.linkedin.com/in/tako8ki/)

### المساهمة

نرحّب بالمساهمات: مرشّح جديد، أو إصلاح، أو مسار تنشره عبر `rtk pipeline share publish`. افتح مشكلة (issue) أو طلب سحب (PR) على [GitHub](https://github.com/rtk-ai/rtk) واقرأ [CONTRIBUTING.md](CONTRIBUTING.md) أولًا.

انضم إلى المجتمع على [Discord](https://discord.gg/RySmvNF5kF).

### إخلاء المسؤولية

انظر [DISCLAIMER.md](DISCLAIMER.md).

</div>
