# Android Parity — 2026-12-18

Новая исходная точка: [Native main 2ecfed0](https://github.com/OryvaMusicApp/Oryva-Native/tree/2ecfed0)
входит в локальный `main` a8f90d3 (+9 коммитов и рабочие изменения). Установленный
`app.oryva.nativepreview` совпадает с локальным arm64 debug APK (SHA-256 `06a7cc6848ed75a1c7e488e5dd3d7df980f739ab576b4e1c94125f78dff7b3ea`).
[Официальный APK](https://github.com/OryvaMusicApp/oryva-app/releases/download/releases/Oryva-1.8.21.apk)
`com.therikky.lane` 10821 на устройстве совпал с GitHub (`41350f7f65beec7f1c92f2ced40804505eef373fb2d1f427a0acce48e7ed6590`).
[Исходники оригинала](https://github.com/OryvaMusicApp/oryva-app/tree/c21066d/src/features)
и [Android](https://github.com/OryvaMusicApp/oryva-app/tree/c21066d/android/app/src/main/java/com/therikky/lane).
После публикации APK (16 декабря 22:34 UTC) в main — исправления упаковки Desktop
и [оформление публичных ссылок](https://github.com/OryvaMusicApp/oryva-app/commit/c21066d).
Последние правки src до публикации: 3687bc9 (выбор у артиста, сверка плейлистов,
handoff) и 970cdbf (тест). Время публикации не доказывает SHA сборки.

SM-A175F, Android **17 / API 37** по getprop, 1080×2340, 421 dpi (физически 450),
font_scale 0.9, sr-Cyrl-RS. Обе исходные сессии уже активны; совпадение количества
лайков не доказывает идентичность аккаунтов. Личные снимки вне репозитория.

## Матрица исходного состояния

Ф / В / П = функции / визуал / поведение. U Unverified, P Partial, M Missing,
B Broken, V Verified. Знаменатель — все 26 групп для каждой оси, числитель —
только V после сквозного теста группы на устройстве. Старт: **0/26, 0/26, 0/26**
подтверждено; это покрытие приёмкой, не оценка объёма написанного кода.

|Приоритет и сценарий оригинала|Native: наблюдение или открытая проверка|Ф/В/П|
|---|---|---|
|P0 PlayerHolder: focus, noisy|нет подписки на потерю выхода и фокус|M/U/M|
|P0 LanePlaybackService: экран блокировки, Bluetooth, notification|в manifest только NativeActivity, нет сессии и сервиса|M/U/M|
|P0 вход, регистрация, human check, код восстановления|проверить IME, неверный код, повтор и отказ|U/U/U|
|P0 refresh и смена владельца|проверить expiry, kill, reboot, отсутствие чужого кэша|U/U/U|
|P0 handoff данных и медиа|разные package, проверить перенос и откат после обновления|U/U/U|
|P0 фон, восстановление, смена сети|hot возврат наблюдался; нужны блокировка, Wi-Fi → LTE и час воспроизведения|U/U/U|
|P1 Home: волна, баннеры, история, чарты, миксы|сверить порядок, загрузку, повторы и пустую выдачу|U/U/U|
|P1 My Vibe, Flow|настройки характера, язык, refill, смена визуализатора|U/U/U|
|P1 Search|история, фильтры, отмена старых ответов, Back|U/U/U|
|P1 MobileMiniPlayer: удалённое устройство, transport|виден исполнитель вместо отдельной строки Connect в коде; круглая кнопка вместо плоской|P/P/U|
|P1 полноэкранный плеер|жест закрытия, переход обложки, таймер, скорость, EQ|U/U/U|
|P1 очередь|shuffle, repeat, seek, reorder, быстрый next, конец очереди|U/U/U|
|P1 Library: сетка и системные подборки|на телефоне разный состав и счётчик кэша; проверить локальность, порядок, размеры|P/P/U|
|P1 избранное и плейлисты|создание, совместное редактирование, запись и сверка после offline|U/U/U|
|P1 артист, альбом, новые релизы|выбор нескольких, переход к кредитам, пагинация|U/U/U|
|P1 меню и multiple selection|long press, sheet, добавление, отмена, недоступные записи|U/U/U|
|P1 lyrics и обсуждения|sync, seek, редактор, отправка и удаление комментария|U/U/U|
|P1 профиль и social|подписки, приватность, фото, ссылки и ошибки|U/U/U|
|P1 Connect|два устройства, takeover, потеря связи, повторная команда|U/U/U|
|P1 YouTube и SoundCloud|реальный вход, PoToken, HLS, истечение URL, регион|U/U/U|
|P1 Spotify, Яндекс Музыка|OAuth, импорт, отмена, повтор, дубликаты и отзыв|U/U/U|
|P1 локальная музыка, downloads|нет READ_MEDIA_AUDIO в manifest; проверить варианты доступа, лимит, offline|U/U/U|
|P1 Wrapped и объявления|сроки, просмотр, повторное открытие, обязательное обновление|U/U/U|
|P1 Share и deep links|нет VIEW/SEND intent filters, проверить исходящий chooser|P/U/U|
|P2 настройки, оформление и языки|AMOLED, светлая, системная, длинный перевод, масштаб, insets|U/U/U|
|P2 MobileNav и жесты|на экране четыре вкладки; 56 против 58 dp, 22 против 23 dp, проверить haptics|P/P/U|

## Метрики и доказательства

Разовые `dumpsys meminfo` главного процесса при разных экранах, KiB PSS/RSS/USS
(private dirty + clean): оригинал Home 359269/488693/303993, Native debug Library
271372/361323/240823. `am start -W` HOT 206/81 ms соответственно. Это не сравнение
release, не учитывает отдельный WebView. Оригинальный APK 20 676 646 байт.
Открыты парные release-прогоны: размер установки, cold/warm, CPU idle/play,
Perfetto GPU/frame time/FPS/jank, страницы, поиск, обложки, Play/Next → PCM,
сеть, батарея, температура и рост памяти за 30–60 минут.

## Итерация 1 — [57c6e3b](https://github.com/OryvaMusicApp/Oryva-Native/commit/57c6e3b) (локально)

Сборки arm64 debug из рабочего дерева (включая ранее существовавшие правки).
Установлены отдельно `.baseline` и `.fixture`, с синтетическим WAV и 1850 лайками.
Обновление установленного авторизованного preview невозможно одноразовой подписью
скрипта без удаления данных. Для будущего измерения профиля Cargo release добавлен
`ORYVA_PREVIEW_RELEASE=1`; он не меняет подпись на production.

|Сценарий|До → после на SM-A175F|Статус после|
|---|---|---|
|MediaSession|Во время игры `list-sessions` видел только оригинал → появилась Oryva, метаданные и позиция. `cmd media_session dispatch` pause → play → next → previous → pause; `dumpsys` показал PLAYING/PAUSED и смену трека 1 → 2 → 1.|Partial: нет службы, уведомления, обложки, кастомных команд like/repeat; seek, Bluetooth и lock screen не проверены|
|Аудиофокус|Отдельная временная Activity получила `AUDIOFOCUS_GAIN` (`grant=1`); Native перешёл из PLAYING в PAUSED на 4608 мс. Проба удалена.|Partial: transient loss с автовозвратом не реализован, реальное отключение гарнитуры Unverified|
|Сворачивание|Home → системная pause в фоне → PAUSED на 3744 мс → возврат HOT 72 мс.|Partial: короткий сценарий WAV, без длительного теста|
|Dock и Connect|56 dp, обложка 40 dp, поля 8/4, индикатор с отступами, плоский transport и вывод имени peer при mirroring. Выбор вкладок Home → Library → Home → Library записан у всех трёх сборок.|Partial: на реальном peer надо проверить перевод, жест смены трека и синхронизацию|
|MobileNav|58 dp, иконки 23, opacity 0.5 и переход 150 мс. RGB MAE относительно оригинала на статичной области `(0,2155)–(1080,2290)` вкладки Library: 12.144 → 6.992 из 255. Различаются шрифт и растеризация.|Partial|
|Следующий трек в избранном|Первая проверка превысила 4 с. Повтор с лимитом 10 с: Next 4361 мс, Previous 4316 мс от конца ADB dispatch до наблюдения PLAYING, в Library отдельный прогон порядка 1 с.|Broken: задержка на 1850 строках, это не PCM|

[Java](../oryva-prototype/android/PlaybackControls.java) ·
[Rust](../oryva-prototype/oryva-ui/src/android_media.rs) ·
[ADB smoke](../oryva-prototype/scripts/android-transport-smoke.py) ·
[Slint](../oryva-prototype/oryva-ui/ui/app.slint).
MediaSession публикует переходы и корректирует дрейф от 300 мс вместо отправки
метаданных на каждом тике. Отдельная сессия Connect не управляется медиакнопками.

`gfxinfo` для NativeActivity показал 0 кадров: процентили недействительны.
В `next.pftrace` Perfetto за 11,5 с: `android_main` 7672 мс CPU, всего 12
`eglSwapBuffers`, интервалы 2191/2127/2075 мс на переходе в избранное, сам
swap ≤8,26 мс. Нет строк FrameTimeline для Native. Для оригинала накопленный
`gfxinfo` за весь процесс: 20583 кадра, jank 33,04%, p50/95 46/69 мс; выборки разные.
Cold `am start -W` baseline/fixture 1501/1487 мс (по одному запуску, не статистика).
Linux `cargo test --locked --workspace -j 2`: 403 прошли, 11 пропущено.
`cargo build --locked --release -p oryva-ui -j 2`: успешно. CI трёх ОС не проверена.

Артефакты только локально: `/tmp/opencode/android-parity-20261218/` (временное
хранилище, возможны личные данные). `ref/base/after` с суффиксами `-home.png`,
`-library.png`, `.h264`; `home-comparison.png`, `library-comparison.png`,
`dock-comparison.png`, `nav.png` (оригинал, до, после, две абсолютные разницы).
В dock отличаются трек, статус и источник; в библиотеке — контент. Полноэкранный
pixel diff некорректен. `library-before.png` — авторизованный Native до правок,
не подменять им синтетическую baseline. V по группам по-прежнему 0/26 на каждой оси.

### Контрольная трасса навигации

[ADB-сценарий](../oryva-prototype/scripts/android-nav-trace.py) и
[SQL для trace_processor](../oryva-prototype/scripts/android-nav-trace.sql):
16 секунд, старт в Library, 3 пары Home → Library с интервалом 2 с.
В таблице только PID основного процесса. RSS/PSS/USS в KiB до → после,
CPU в мс по `sched`. Команды ввода не гарантируют отрисовку каждой страницы.

|Сборка|RSS|PSS|USS|CPU|Кадры|
|---|---:|---:|---:|---:|---|
|1.8.21 release|426081 → 564109|293222 → 430545|235049 → 373069|14787,5|FrameTimeline: 69 late / 156, p95 84 мс|
|Авторизованный Native debug до правок|296191 → 340447|231983 → 263295|169547 → 213659|21707,5|198 eglSwapBuffers, FrameTimeline нет|
|57c6e3b debug fixture|343402 → 377479|268068 → 305320|219430 → 253743|16388,9|57 eglSwapBuffers, FrameTimeline нет|

Сравнивать EGL swaps и кадры FrameTimeline как FPS нельзя. Это диагностика,
не доказательство выигрыша и не тест утечки памяти. В двух чужих прогонах
свёрнутая `.fixture` на паузе всё ещё расходовала 4,5–4,7% одного ядра:
нужна проверка таймеров и аудиовыхода. Трассы и JSON рядом со снимками.
В отдельном опыте кэширование `LikedTile` через `cache-rendering-hint` не помогло:
Next → наблюдение PLAYING 4203 → 6265 мс, CPU android_main за 17,5 с
9378 → 13682 мс (`fixture.pftrace`, `tile.pftrace`). Эксперимент удалён.
