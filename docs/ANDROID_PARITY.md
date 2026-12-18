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
