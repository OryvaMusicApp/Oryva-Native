# Oryva Native 2.0.0 — 28 декабря 2026

**NO-GO.** Владелец подтвердил успешное обновление Android 1.8.21 → 2.0.0 Stable и перенос данных на своём устройстве. Остаются CI, 13 авторизованных тестов и проверка перехода на desktop. Релиз, теги и production не изменялись.

Код: `e5cad7ded33b6249be46956ce52743f5c1cc4660` (`main`, локально). База `56483e7d515cd2b9d2ed4dd97ce092ca0f9d8287`. Включены 35 исходных путей. Отчёт вне коммита, чтобы его SHA однозначно определял тестируемый код. Доказательства ниже — имена файлов в локальном `.git/stable-200/`. Исходник аудита: `~/Downloads/ORYVA_NATIVE_FULL_AUDIT_2026-12-27.md`, эталон `oryva-app@c21066d`.

## Контрольные точки

| Проверка | До | После |
|---|---|---|
| Workspace | 655 / 0 / 48 (успешно / ошибки / пропуски) | `workspace10.log` **660 / 0 / 48**, exit 0. Промежуточный `workspace7.log` 658 / 0 / 48. `workspace9` остановился на инициализаторе теста кэша, исправлено вторым коммитом. |
| Дополнительные | 23/26 сразу, 26/26 с повторами | **35/35** на финальном коде, по одному запуску: `platform-final.log` 24/24, `ui-final.log` 11/11. На промежуточном коде `platform-live.log` 19/21, `ui-live.log` 8/8. |
| Зависимости | 2 уязвимые версии, 10 unmaintained, 1 yanked при обновлении базы | `audit6.json`, exit 0: 0 уязвимостей, 4 unmaintained, 1 yanked |
| Linux | release, восстановление окна на Xvfb/Openbox, виртуальный вывод | `linux10.log`, `packages10.log`, `verify-packages.log` — exit 0. Release, ZIP, tar.gz, AppImage, DEB и RPM; все 12 записей SHA256SUMS совпали. |
| Android | `oryva-platform` ARM64 и ARMv7, без APK Stable | `arm64-10.log`, `armv7-10.log`, `javac.exit`, `dex.exit` — exit 0. Обе release-библиотеки и DEX собраны отдельно. Нет подписанного Native APK и проверки устройства. |
| Windows и macOS | Нет подтверждения на новом SHA | `ci-final.log`: 0 запусков на SHA, `actionlint.exit` 0. `handoff10.log`: 6 синтетических feeds, 4 подмены отклонены, установок 0. |

`oryva-native --which` указывает на `main`, `oryva-native --version` и проверка AppImage показали `e5cad7ded33b`, Native 2.0.0. В ZIP, tar.gz, RPM и DEB бинарник совпал с release по SHA-256 (`bin-compare.log`, `verify-packages`). Локальный номер упаковки 1, пакет `oryva-native-preview`, путь `/opt/oryva-native-preview`; отдельно подтвердить замену установленного Electron, прежде чем выпускать Linux-пакеты. Пакеты не устанавливались. Артефакты: `oryva-prototype/target/desktop-release/`.

Android: `--build-only` по очереди для каждой ABI. Обе ELF экспортируют `ANativeActivity_onCreate`, нет неопределённых `_ZNSt6__ndk1*`; выравнивание LOAD ARM64 0x4000, ARMv7 0x1000. ZIP-выравнивание и проверка сертификата конечного APK ожидают подписи. Время release: Linux 5:57, ARM64 8:53, ARMv7 10:13; максимальная измеренная память scope каждого из трёх заданий около 8 ГиБ (`*.mem`).

### Безопасность

`RUSTSEC-2026-0724`: неизвестное поле заголовка могло остановить чтение D-Bus. В `closure-audit.json` обе версии уязвимы. В `Cargo.lock` цепочка `oryva-platform → keyring 3.6.3 → secret-service → zbus 4.4.0` была опциональной, `cargo tree -i` не показал активного пути. Криптография и vendored теперь включены непосредственно на используемом `dbus-secret-service 4.2.0`. Ключи и идентификаторы хранилища сохранены.

Активные пути `oryva-ui`, `ksni 0.3.9` и `slint → i-slint-backend-winit 1.19.1` требовали `5.19.0`. Теперь `ksni 0.4.0`, локальная копия backend 1.19.1 с обновлённым XDG и прямой клиент используют одну `6.9.0` (`tree6.log`). Обновлены MPRIS, портал сочетаний клавиш и трей. `serde_json` 1.0.157. Исключений аудита нет. Предупреждения: `bincode 2.0.1`, `chrono 0.4.45`, `pin-utils 0.1.1`, `ttf-parser 0.25.1` без сопровождения; `field-offset 0.3.6` отозван. Вручную проверить регистрацию горячих клавиш и меню трея.

### Перенос данных

`large-import.log`, `large-check.log`: из 10 000 синтетических записей (1 000 локальных, одна некорректная) осталось 8 999; индекс 9999 → 8998, пауза, 12 000 мс, громкость 0,33. Импорт, проверка, повтор и два отката завершились с кодом 0. Проверена SQLite-копия в архиве, версия записи 1. В тестовой сборке CLI импорт занял 0,20 с, максимум 27 084 КиБ. Это проверка экспортированного формата, без реальных данных пользователя.

Для Android код читает `liner_auth_session` и `liner_player_session_v2` из локального origin `https://localhost/` без сетевой загрузки. Сессия сохраняется в Android Keystore с шифрованием файла; при выходе маркер предотвращает повторный перенос. Данные WebView на диске не удаляются. Снимок привязывается к backend и ID после ответа сервера. Проверить origin, работу маркера, WebView и повтор после прерывания на реальной установке обязательно. Локальные файлы и несинхронизированные данные библиотеки этим путём не переносятся.

### API, сессии, источники

`api.oryva.ink` — аккаунты. Для `GET /v1/client-policy` и `/v1/public/profile-by-username` там 404 `NOT_FOUND`; `oryva.ink` также не обслуживает эти API. Действующий маршрут `oryva-links/sharing/wrangler.jsonc` — `lane-app.site/v1/*`, обработчики в `oryva-app/sharing/worker.mjs`. Это действующий адрес сервиса Oryva, отдельный от открываемых пользователем ссылок `oryva.ink/s/`. Перенос DNS/Worker не выполнялся. Оба GET публичные, без токена. Policy: 200, schema 1; публичный поиск: 200, `backend=hyprr`, затем `exact=1` по возвращённому имени — тот же ID. Неточное имя при `exact=1` либо отсутствующий пользователь дают 404. Ошибка первоначального теста состояла в том, что поисковую строку приняли за точное имя. `network8.log` также подтверждает 401 без сессии и отказ неверного входа. На ошибке policy клиент возвращает `None`; профиль различает отсутствие и прочие ошибки HTTP.

Тесты ротации, повторного восстановления после таймаута, отзыва и изоляции прошли с тестовыми данными; `live_keyring_roundtrip` использовал отдельную запись ОС. `live_integration_restore` теперь требует настоящего входа, refresh и восстановления тем же владельцем в новом клиенте, но применяет тестовое хранилище. Отдельно нужен запуск с реальным хранилищем после перезапуска. Доступ к значениям GitHub Secrets отсутствует. В workflow исправлено сопоставление имеющихся имён `LANE_NATIVE_TEST_*`.

`live.log`: на локальном WAV при громкости плеера 1% проверены активные соединения PipeWire с динамиками, Buds3 Pro, снова динамиками; позиции 576 → 1152 → 1728 мс. Это тест движка, без оценки качества звука и переключателя в интерфейсе. Поиск SoundCloud 3 результата, Audius 8. `platform-live.log`: Element WSS handshake, Spotify/Deezer/YouTube public album imports, Apple, Яндекс и метаданные релиза. Успех поиска не подтверждает потоковое воспроизведение или запись в библиотеку.

### Три нестабильные проверки

1. `live_youtube_playlist_tracks`: `NotPresent` в `stable-extra.log`. Добавлен публичный идентификатор по умолчанию с сохранением `ORYVA_TEST_PLAYLIST`; по-прежнему проверяется непустой список.
2. `live_device_endpoints_reject_unregistered_client`: в checkpoint обновлено ожидание на HTTP 401 для обоих endpoint и `Error::Configuration`. Положительный вход не проверялся.
3. `live_music_search_smoke`: воспроизведено отсутствие записи в первой десятке; также падал `live_playlist_recording_duration`. `recording.log`, `alternates.log` показали изменчивую смешанную выдачу, radio edit, соседнее произведение и нулевые длительности. Первый вариант исправления не прошёл 6 из 20 проверок (`post-*`). Теперь учитываются меню альбомов карточек и строк с уже известной длительностью; поиск сопоставляет исполнителя и заголовок, импорт проверяет версию и воспроизводимость. Регрессия `import_can_follow_album_menu_without_changing_normal_search`. `album-1..5.log`: 20/20 при 1–5 потоках, включая поиск в top-10 и длительность 320 ± 4 с. Зависимость от выдачи внешней службы остаётся.

## Реестр оригинального аудита

Пути сокращены относительно `oryva-prototype`: P — `oryva-platform/src`, U — `oryva-ui/src`, S — `oryva-storage`, V — `oryva-ui/ui`. ACCEPTED означает зафиксированное решение владельца.

| ID | Проблема | Состояние, файлы и доказательство | Статус |
|---|---|---|---|
| ON-01 | Старые ссылки Lane не открываются | `P/catalog.rs` принимает `oryva.ink/s/`, тест отвергает старую ссылку. Поддержка исключена владельцем. | ACCEPTED |
| ON-02 | Нет полной миграции, локальный трек прерывал импорт | `S/src/lib.rs`, `S/src/bin/oryva-import-player.rs`, `S/tests/sqlite.rs`: фильтрация, пересчёт позиции, проверка владельца, повтор, прерывание, rollback. Android: `LegacySession.java`, `OryvaApplication.java`, `P/android_vault.rs`, `P/account.rs`, `U/account.rs`, `U/desktop.rs`. Тесты `capacitor_import_*`, `pending_capacitor_*`. Реального переноса профиля нет в доказательствах. | PARTIAL |
| ON-03 | Нет проверяемой доставки и отката | `P/updates.rs`, `U/settings.rs`, `V/settings.slint`, `android/UpdateProvider.java`, `scripts/desktop-preview.py`: канал, версия, размер, SHA-256, временный файл, передача установщику. `stable_channel_and_atomic_download`, `live_stable_release`, `handoff10.log`. Нужны установки, прерывание и восстановление. | PARTIAL |
| ON-04 | Preview несовместим с подписью и ID Android | `scripts/android-preview.sh`, manifest и CI отделяют Stable; `old-badge.log`, `old-sign.log`, `old-lineage.log` подтверждают только 1.8.21. Нет подписанной 2.0.0 и устройства. | BLOCKED |
| ON-05 | Уязвимые serde_json и zbus | Манифесты, lock, `vendor-slint-winit`, `U/{mpris,tray,global_shortcuts/portal}.rs`. Дерево и аудит выше, MPRIS `desktop_card_round_trip` пройден. | CLOSED |
| ON-06 | Первая привязка Яндекса на телефоне недоступна | Ограничение `U/imports.rs` согласовано; сохранена зависимость от ранее связанной сессии. | ACCEPTED |
| ON-07 | Нет Wrapped 2026 | Годовой выпуск состоялся; перенос исключён, изменений нет. | ACCEPTED |
| ON-08 | Диалог и копирование блокировали UI | `U/main.rs`, `U/downloads.rs`: асинхронный диалог, отдельный поток, временный файл и запрет перезаписи; `export_never_overwrites_a_user_file`. Нужен замер на медленном томе. | PARTIAL |
| ON-09 | Три старых поиска блокируют четвёртый | `U/remote.rs`: отдельное место для четвертой ревизии, тест `fourth_search_starts_before_three_obsolete_responses`. При четырёх зависших запросах следующий ждёт; общей отмены HTTP нет. | PARTIAL |
| ON-10 | Фоновая синхронизация задерживает выход | `U/account.rs`, `V/login.slint`, `V/settings.slint`: разрешён выход при чтении, проверка отмены до и после секций, сериализация refresh сохранена. `logout_discards_inflight_sync_and_stops_following_reads`. Текущий сетевой вызов может задержать выход. | PARTIAL |
| ON-11 | Неограниченные снимки, задержка завершения | `U/desktop.rs`: один ожидающий снимок, синхронный барьер 10 с, тест порядка со 100 записями. Клонирование очереди и ожидание истории в `U/playback_history.rs` остаются. Нет замера на большом профиле. | PARTIAL |
| ON-12 | Panic при отказе запуска аудиопотока | `U/audio_lifecycle.rs`: ленивый запуск, ошибка в Pending, уведомление UI и повтор; вспомогательное освобождение также без `thread::spawn` с panic. `stopped_worker_reports_error_and_allows_retry` проверяет разрыв канала и повтор, исчерпание ресурсов ОС не моделировалось. | CLOSED |
| ON-13 | Settings превышает 16,67 мс | `U/main.rs`: нет новых измерений физического дисплея; виртуальные smoke не подтверждают бюджет кадра. | OPEN |
| ON-14 | Зависимости Electron, включая semver | `oryva-app/pnpm-lock.yaml` вне Native. Условно неблокирующее по решению владельца; граф Electron не менялся, повторное сканирование не выполнялось. | OPEN |
| ON-15 | Форматирование и Clippy | Замечания Core не исправлялись массово. `git diff --check` не заменяет fmt/Clippy. Условно неблокирующее. | OPEN |
| ON-16 | Два StubAudioBackend и старые адаптеры | `P/lib.rs`, `audio_adapter.rs`, крупные модули UI. Очистка отложена по решению владельца. | ACCEPTED |

## Разбор 48 пропусков

Все 48 имеют `#[ignore]`. Группы ниже взаимоисключающие; возможные дефекты указаны отдельно. Список сверяется с `final-workspace.log`, одноимённые `live_artist_page` принадлежат разным модулям.

Сравнение `ignored.txt` и `extras-ok.txt` для финального кода оставляет ровно 13 проверок с аккаунтами. Для шести аудиотестов использован ALSA null, для MPRIS — отдельный D-Bus. Аппаратная проверка `live.log` выполнялась отдельно. `no-signing.log`: без оригинальных материалов скрипт Stable остановился с кодом 1 до сборки.

| Число | Условие | Тесты |
|---:|---|---|
| 2 | Платформа | `desktop_card_round_trip` (изолированный D-Bus), `live_keyring_roundtrip` (разблокированное хранилище) |
| 6 | Аудиовыход | `actual_output_transport` и варианты `_crossfade`, `_desktop_recovers_prefetched_audio_without_advancing`, `_http_cache_and_playback`, `_resumes_after_denied_range_and_failed_relay`, `_vibe_start_and_next` |
| 2 | Долгий таймер или внешний инструмент | `streaming_cooldown_preserves_commands_and_coalesces_state`, `synthetic_native_decoders` |
| 13 | Авторизованная сессия или привязка Element | `live_comment_routes`, `live_integration_restore`, `live_element_session_roundtrip`, `live_element_grid`, Element: `live_account_avatar`, `live_artist_page`, `live_artist_search`, `live_element_lyrics`, `live_favorite_artwork`, `live_linked_playback`, `live_oryva_liked_art`, `live_recording_metadata`, `live_shared_track_artwork` |
| 25 | Внешние службы и изменяемые данные | `live_account_contract`, `live_apple_shaman`, `live_mixed_channel`, `live_country_ukraine`, `live_home_catalog_smoke`, `live_music_search_smoke`, `live_public_artist_and_search`, `live_youtube_playlist_tracks`, releases: `live_artist_page`, `live_general_artist_discographies`, `live_mur_discography`, `public_vibe_playlists`, `live_handshake`, `live_apple_score`, `live_playlist_recording_duration`, `live_public_album_imports`, `live_device_endpoints_reject_unregistered_client`, `live_stable_release`, `live_element_public_album_art`, `live_profile_picker_sha`, `live_all_includes_youtube_music`, `live_public_top_thirty`, `public_vibe_profiles`, `public_vibe_tags`, `public_instrumental_cold_start` |

Самый высокий риск пропусков: 13 сценариев реальной сессии, особенно обмен грантом Element и синхронизация после refresh. У `live_linked_playback` дополнительно требуется заглушённое устройство. Группа вывода чувствительна к реальным драйверам. В публичной группе выявлялись дефекты отбора записи и неверные предпосылки тестов, см. выше. Исключения для получения зелёного статуса не добавлялись.

## Приёмка после push — 28 декабря

1. `main` на GitHub подтверждён: `e5cad7ded33b6249be46956ce52743f5c1cc4660`.
   [Push](https://github.com/OryvaMusicApp/Oryva-Native/actions/runs/52180561963),
   [установщики и Preview](https://github.com/OryvaMusicApp/Oryva-Native/actions/runs/52180581865).
   Не устанавливать Preview поверх Stable.

### Подпись Stable — выполнено

[Подписание](https://github.com/OryvaMusicApp/oryva-app/actions/runs/52184410670)
в отдельной ветке `acceptance/native-2.0.0-e5cad7d` репозитория `oryva-app`.
Зафиксированы источник Native №52180581865, артефакт 18005861006, SHA-256 архива
и APK. Пересобраны ресурсы Stable из исходников `e5cad7d`. DEX и обе библиотеки
совпали с CI побайтно. При проверке локально совпали все распакованные файлы.
Сертификат и цепочка с правами совпали с опубликованной 1.8.21.
Ключ и пароль остались в `oryva-app`. Обновление на устройстве подтверждено владельцем.
Модель, версия Android и ABI не указаны. Отдельные сценарии ниже требуют самостоятельной проверки.
В первом push CI на macOS Intel получен Timeout в `spotify_uses_public_pkce_and_registered_loopback`;
запущен повтор сбойных заданий.

### Данные для 13 проверок

Отдельный профиль ОС и связка ключей, тестовый Oryva A с библиотекой,
привязанный Element с аватаром, избранным с обложками и лайком Element
с обложкой среди первых десяти таких лайков в Oryva. Войти через `oryva-native`,
закрыть приложение. Для проверки изоляции нужен второй тестовый Oryva B.
`LANE_NATIVE_TEST_EMAIL` и `LANE_NATIVE_TEST_PASSWORD` уже заданы в CI. Подтвердить актуальность.
CI smoke отдельно проверяет вход и восстановление.

- `live_integration_restore` — ввод через stdin ниже. `live_comment_routes` — сохранённый вход A.
- Девять `element::tests` из таблицы и `live_element_grid` требуют привязку Element.
  Подготовить `ORYVA_ELEMENT_TEST_QUERY` (исполнитель с треками, текстом в первых
  трёх результатах и доступным воспроизведением; при необходимости разные запросы),
  `ORYVA_ELEMENT_TEST_TRACK` (`el:число` с обложкой) и `ORYVA_TEST_RECORDING`
  (JSON реальной записи по образцу `{"id":"el:123","title":"Название","artists":"Исполнитель","coverUrl":"","durationMs":180000,"playCount":0}`).
- `live_element_session_roundtrip` синхронизирует сессию на сервер. Только с отдельным
  разрешением на тестовом контуре. При расхождении существующей привязки остановиться.

Запускать последовательно по полным именам из `.git/stable-200/ignored.txt`:
`cargo test --locked -j 2 -p oryva-platform 'ПОЛНОЕ_ИМЯ' -- --ignored --exact --test-threads=1`;
для `covers::tests::live_element_grid` использовать `-p oryva-ui`. Для каждого
требовать ровно один прошедший тест; сохранить только приватные логи.

### Устройства — протокол для владельца

Записать ОС, ABI, версию до и после, SHA сборки, расхождения без личных данных.
Только тестовые профили и проверенная резервная копия. Сначала пройти обычный путь.

1. Android: чистая установка Stable на отдельном устройстве, вход A, воспроизведение,
   перезапуск. На другом профиле с 1.8.21 зафиксировать данные по списку ниже.
   Открыть проверенный APK через «Файлы». Ожидать «Обновить», одну иконку и
   сохранение данных. При предложении удаления или установке второй копии остановиться.
   Проверить первый запуск без сети, затем с сетью и после перезагрузки. Сравнить
   владельца, число и порядок записей, настройки и позицию. Проверить локальный
   файл отдельно: импорт очереди отфильтровывает локальные записи.
2. Windows, macOS и Linux: отдельно чистый профиль и копия профиля 1.8.21.
   Установить пакет соответствующей ОС, открыть из штатного меню.
   Проверить подсказку и цель ярлыка, число установок, вход и те же данные.
   Отдельная установка или необходимость ручного экспорта — зафиксировать как
   разрыв автоматической миграции. Ручной импорт ниже тестировать на другой копии.
3. Везде проверить выход A → вход B → перезапуск → возврат A:
   у B нет очереди, истории и привязок A. При потере данных остановить приёмку,
   сохранить обе копии. Не удалять приложение, не чистить данные и не понижать версию.

### Команды после снятия блокеров

1. Подтвердить максимальный доставленный versionCode и готовность тестового аккаунта.
2. Отдельно запустить тестовый аккаунт и проверить результаты CI на этом SHA:

```bash
set -eu
repo=OryvaMusicApp/Oryva-Native
sha=e5cad7ded33b6249be46956ce52743f5c1cc4660
test "$(gh api repos/$repo/commits/main --jq .sha)" = "$sha"
gh workflow run rust.yml -R "$repo" --ref main -f desktop_release=false -f android_release=false -f android_stable=false -f authenticated_smoke=true
gh run list -R "$repo" --commit "$sha" --json databaseId,headSha,conclusion,status,event
```

Для отдельной проверки ротации использовать тестовую учётную запись в приватном терминале, без трассировки команд и записи ввода:

```bash
set +x
read -rs -p 'Test email: ' email
read -rs -p 'Test password: ' password
printf '%s\n%s\n' "$email" "$password" | (cd oryva-prototype && cargo test --locked -p oryva-platform live_integration_restore -- --ignored --test-threads=1)
unset email password
```

3. Android: тестовый аппарат API 33+, резервная копия, проверить максимум кодов среди разосланных пакетов и CI. Опубликованная `Oryva-1.8.21.apk` из тега `releases` имеет `com.therikky.lane`, 10821, min/target 33/36. План 2.0.0 — тот же ID, 20000, min/target 33/36. Не устанавливать, если уже доставлен код ≥20000. `.legacy` и Preview не входят в этот переход. Получить артефакт из успешного запуска сборки:

```bash
set -eu
dir=$(mktemp -d)
apk=$HOME/Downloads/Oryva-2.0.0-release-arm64-armv7.apk
echo "1c7aad5de024ceb95d74e768f6549ab26b58726573d94b7e8b646acdee59c6ce  $apk" | sha256sum -c -
t=${ANDROID_HOME:-$HOME/Android/Sdk}/build-tools/35.0.0
"$t/aapt2" dump badging "$apk" > "$dir/badging"
grep -F "package: name='com.therikky.lane' versionCode='20000' versionName='2.0.0'" "$dir/badging"
grep -F "minSdkVersion:'33'" "$dir/badging"
"$t/apksigner" verify --verbose --print-certs "$apk" > "$dir/verify"
grep -Fx 'Signer #1 certificate SHA-256 digest: 96d841358dfcc54f602cf18be3f17fa28cd6c839e80e9dc1963058d3c6a39a5e' "$dir/verify"
"$t/apksigner" lineage --in "$apk" --print-certs > "$dir/lineage"
grep -Fx 'Signer #1 in lineage certificate SHA-256 digest: 5751ec882b132c0f967fe4e6309f6e62d8441dcd419da10904ab5d1c0d1afc69' "$dir/lineage"
grep -Fx 'Signer #2 in lineage certificate SHA-256 digest: 96d841358dfcc54f602cf18be3f17fa28cd6c839e80e9dc1963058d3c6a39a5e' "$dir/lineage"
unzip -tq "$apk"
for abi in arm64-v8a armeabi-v7a; do unzip -Z1 "$apk" | grep -Fx "lib/$abi/liboryva_ui.so"; done
"$t/zipalign" -c -P 16 4 "$apk"
adb get-state
adb shell dumpsys package com.therikky.lane | grep -E 'versionCode=10821 |versionName=1\.8\.21$'
```

На установленной 1.8.21 войти тестовым пользователем, включить Resume, сохранить настройки, лайки, плейлист, очередь с локальной записью в середине, позицию и режимы shuffle/repeat. Дождаться синхронизации, закрыть приложение. На каждом ABI отдельно:

```bash
adb install -r "$apk"
adb shell dumpsys package com.therikky.lane | grep -E 'versionCode=20000 |versionName=2\.0\.0$'
```

Открыть с иконки, проверить владельца, настройки, исключение локальной записи без смещения текущего трека, возобновление с паузы, библиотеку и очередь. Повторить после `adb shell am force-stop com.therikky.lane` и после истечения access token. Проверить выход, вход другим пользователем, отсутствие данных первого и повторного импорта. Не очищать данные, не удалять приложение и не применять downgrade. При сбое сохранить исходный профиль и остановить распространение.

4. Desktop: на копии профиля 1.8.21 проверить документированный экспорт `liner_player_session_v2` с квалифицированным owner и `oryva-import-player`, затем `--verify`, повтор, прерывание и `--rollback` до пользовательских изменений (`oryva-storage/README.md`). Автоматического чтения Electron keychain и переноса всех несинхронизированных данных нет. На Linux, Windows и macOS проверить установщик, получение следующего подписанного пакета на стенде, сетевой обрыв, отказ подменённого файла, восстановление из копии. Для отката использовать восстановление тестового снимка либо исправленную сборку с возрастающей версией. Не перезаписывать живой профиль.
5. Проверить привязанные аккаунты YouTube, SoundCloud, Element и остальные источники: воспроизведение, seek, смена трека и устройства, повтор, shuffle, рестарт, импорт и синхронизация между устройствами. Зафиксировать время Settings на реальном ПК и завершение на большой библиотеке. При расхождении владельца или данных остановить выпуск.

## Изменённые файлы и метрики

Полный перечень 92 путей: `git diff --name-only 56483e7..e5cad7d` (`release-files.txt`). Обозначение `{a,b}` перечисляет файлы одного каталога.

```text
.github/workflows/rust.yml, .gitignore, .opencode/release.md, .opencode/skills/graphify/SKILL.md, AGENTS.md, opencode.json
oryva-prototype/
  Cargo.lock, Cargo.toml, MIGRATION_PLAN.md
  android/{AndroidManifest.xml,LegacySession.java,OryvaApplication.java,PlaybackControls.java,UpdateProvider.java}
  oryva-platform/Cargo.toml
  oryva-platform/src/{account,android_vault,catalog,client_policy,element/wire,lib,music_search,provider_auth/youtube,release_metadata,updates}.rs
  oryva-storage/{README.md,src/bin/oryva-import-player.rs,src/lib.rs,tests/sqlite.rs}
  oryva-ui/Cargo.toml
  oryva-ui/src/{account,account/library_cache,android_media,audio_lifecycle,desktop,downloads,global_shortcuts/portal,main,mpris,remote,settings,tray,visible_smoke}.rs
  oryva-ui/ui/{app,login,settings}.slint
  scripts/{android-home-vibe-smoke.py,android-preview.sh,check-desktop-handoff.py,desktop-preview.py}
  vendor-slint-winit/
    Cargo.toml, Cargo.toml.orig, README.md
    LICENSES/{GPL-3.0-only.txt,LicenseRef-Slint-Royalty-free-2.0.md,LicenseRef-Slint-Software-3.0.md}
    {accesskit,build,clipboard,drag_resize_window,event_loop,frame_throttle,frame_throttle/apple_display_link,ios,lib,macos,muda,touch_finger_id,wasm_input_helper,windows_settings,winit_compat,winitwindowadapter,xdg_desktop_settings}.rs
    ios/{clipboard,color_scheme,font_size,keyboard_animator,scene,trait_observer,virtual_keyboard}.rs
    renderer/{femtovg,femtovg/glcontext,femtovg/glprobe,skia,sw,vello}.rs
    tests/{hidden_window_frame_throttle,hide_from_window_event,hide_with_external_reference,initial_window_icon,menubar_borrow,redraw_before_reshow}.rs
```

OpenCode: срез `cache-counts.txt`, 153 сообщения с метриками; 16 337 084 токена чтения из кэша, 350 508 входных вне кэша, 0 записи. Доля повторно использованных входных токенов `read / (read + input + write)` = **97,90%**. Это доля токенов в срезе, не доля успешных запросов и не оценка готовности. Сопоставимой метрики до оптимизации нет. Сохранены ограничения 4096 байт и 80 строк.
