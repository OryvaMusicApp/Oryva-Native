# Интеграции Oryva 1.8.21 → Native 2.0.0-dev

Эталон: `Lane-main`, `origin/main` c21066d, версия в `package.json` 1.8.21.
Native: `main` ce89f10 и локальные изменения. В таблице «код» означает сверку исходников, а не успешную авторизацию.

| Действие | Electron | Native | Статус / способ проверки |
|---|---|---|---|
| Яндекс ID | `yandexMusicOAuth.ts`, `electron/yandex-music-account.ts` | `integrations/yandex.rs`, `provider_window.rs` | Код Desktop; первый вход на Android отсутствует |
| Восстановление/отвязка | `integrationSessions.ts`, `sharing/integration-sessions.mjs` | `account.rs::provider_session`, `imports.rs::yandex_account` | Код; тест на равную/устаревшую ревизию и конкурентную отвязку |
| Импорт любимого | `yandexMusicSource.ts`, `yandexMusicImport.ts`, `clientImportManager.ts` | `Access::yandex_likes`, `yandex_import.rs`, `Review::save` | Частично: два обработчика, порядок, допуск 2 с, контроль владельца. Отбор кандидатов Rust требует общей выборки с TS |
| Публичная ссылка | `yandexMusicSource.ts` | `playlist.rs::yandex_tracks` | Метаданные передаются тому же сопоставителю; отдельный тип `yandex-playlist`, чтобы публичная подборка не подменяла личную |
| Повторный импорт | `services/playlistCoverMarker.ts` | `playlist_source`, `ImportPlan::tag`, `Write::FindYandex` | Код: читаются `lane-source` и `oryva-source`, для личного импорта записывается `lane-source`. Проверка до чтения Яндекса и перед созданием; конкурентное создание на разных устройствах сервер атомарно не исключает |
| В избранное | `addYandexPlaylistToLikes`, `copyToLikes` | `ReadLikes`, `Review::save` | Частично: отдельный этап после финализации, повтор ошибок; записи через последовательный account worker |
| Предпочтения | `lane_yandex_music_preferences` в localStorage | `yandex_also_like`, `hide_yandex_imports` | Сохраняются в Native. Автоматический перенос этих локальных настроек Electron не проверен |
| YouTube TV | `tvOauthClient.ts`, `tvDeviceFlow.ts`, `tvTokens.ts` | `provider_auth/youtube.rs` | Разные OAuth-клиенты. Нужна регистрация владельца приложения |
| YouTube: канал, плеер, библиотека | `youtubeAuthSession.ts`, `innertubeClient.ts`, `playbackProfiles.ts` | `Access::youtube`, `youtube_library.rs`, `imports.rs` | Частично: pageId из общей сессии, профиль, библиотека; запись выбора канала и публикация нового локального гранта не подтверждены |
| Миграция YouTube | GET/PUT, fallback `/v1/me/youtube-auth-state` | GET и условное отключение; отдельный локальный vault | Частично: чтение действующего access token. Refresh локального клиента не обновляет истёкший TV-грант Electron. Старый endpoint возвращает только ревизию, не токены |

## Сеть и порядок действий

1. После входа владелец — `backend:userId`. Запрос с Bearer Oryva: `GET https://lane-app.site/v1/me/integration-sessions/{backend}/{yandex|youtube}`. При известной ревизии `?revision=N`. Равная ревизия с `session:null` означает отсутствие изменений, новая с `null` — отвязку. Старая ревизия отбрасывается. `PUT` JSON `{revision,session}` отвечает `{revision}`; `409 SESSION_CHANGED` не даёт права повторить отвязку с новой ревизией. Сервер шифрует payload с привязкой к владельцу и провайдеру. Контракт не менялся.
2. `GET https://oauth.yandex.ru/authorize` с `response_type=token`, публичным `client_id`, одноразовым `state`, `force_confirm=yes`. Проверяется fragment на `https://music.yandex.ru/`. Профиль `GET https://login.yandex.ru/info?format=json`. Запросы к `https://api.music.yandex.net`: `Authorization: OAuth <grant>` → `GET /account/status` → `GET /users/{uid}/likes/tracks?if-modified-since-revision=0` → `POST /tracks`, form `track-ids` из ≤100 ID. Общедоступный `GET /playlist/{ps.id}` — без авторизации. Таймаут 20 с; 429 — максимум три повтора, 1,5/3/6 с с учётом Retry-After, свыше 60 с — ошибка.
3. API текущего backend: `GET /v1/me/playlists`, `POST /v1/me/playlists` с временной приватной меткой, добавление треков, проверка порядка и `PATCH /v1/me/playlists/{id}`. Перед лайками проверяется `GET /v1/me/library/likes-revision`, при изменении — страницы `GET /v1/me/library/tracks?limit=100&fresh=1` с cursor. `PUT /v1/me/library/tracks/{id}` только для отсутствующих записей. Смена владельца останавливает запись.
4. Electron использует `https://www.youtube.com/o/oauth2/{device/code,token}` и клиент из скрипта TV. Native использует `https://oauth2.googleapis.com/{device/code,token}` с регистрацией приложения, `youtube.readonly profile`, открывает `https://www.google.com/device`. `authorization_pending` продолжает опрос, `slow_down` добавляет 5 с. Access token, refresh token, expiry, token type и pageId нужны для полноценного межклиентского PUT. Публиковать несовместимый токен поверх действующей сессии нельзя.

## Диагностика 403

Зафиксировать, где произошёл отказ: выдача кода, экран согласия, обмен токена или `youtube/v3/channels`. Не сохранять URL с кодами, тела ответов или данные пользователей. Для Native Desktop выбрать проект владельца в Google Cloud → Google Auth Platform → Clients → Desktop app, указать локальный файл в `ORYVA_YOUTUBE_CLIENT_JSON`. Для разрешённого TV-потока использовать соответствующий тип клиента. В Audience → Testing добавить именно Google-аккаунт тестировщика. В Data Access проверить запрашиваемые scopes; для `accessNotConfigured` включить YouTube Data API v3 в том же проекте. Для внешней публикации пройти требуемую Google верификацию. Без диагностики конкретного отказа статус Testing остаётся гипотезой.

## Приёмка

18 декабря: проверка `live_integration_restore` с отдельным хранилищем в памяти прошла реальный вход Oryva, чтение списка плейлистов и обеих серверных сессий. Обе сессии пустые, личного импорта Яндекса нет. До обращения за данными провайдеров тест не дошёл. В установленном на Samsung SM-A175F приложении 1.8.21 открыты обе страницы интеграций; у текущего профиля Яндекс уже подключён, поэтому этот профиль не использовался для записи или отвязки. Холодный запуск 583 мс.

Фикстура `oryva-platform/tests/fixtures/yandex-recordings.json` содержит 11 решений о дубликатах. `scripts/check-yandex-recordings.mjs` выполнил их через оригинальный TypeScript из c21066d. У `cargo fmt --all -- --check` есть расхождения и в не затронутых этой задачей модулях, начиная с `oryva-audio/src/engine.rs`.

Нужны реальные проверки входа, миграции, импорта, удалённой отвязки и воспроизведения на версиях с одной учётной записью. Отдельно нужны сравнения окон Electron и Native и проверка физического Android. Рендер Slint с синтетическими данными не заменяет эти проверки. Не продвигать сборку до CI на точном коммите для Linux, Windows и macOS.
