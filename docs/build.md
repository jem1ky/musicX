# Сборка Windows и Android

Проект использует Node.js 24, Rust 1.90.0, Tauri 2 и Java 17. Для Windows необходимы инструменты C++ Visual Studio, Windows SDK и WebView2 Runtime. Для Android нужны Android SDK Platform 36, build-tools, NDK 29.0.14206865 и Rust targets для нужных архитектур. Актуальные настройки сборки также находятся в `.github/actions/setup` и `.github/workflows/`.

В этой локальной среде инструменты установлены на диске D. Перед работой в PowerShell загрузите настройки и перейдите в каталог проекта:

```powershell
. D:\AudionDev\activate.ps1
```

Установите зависимости из lock-файла командой `npm ci`. Проверка интерфейса: `npm run check`. Сборка Windows: `npm run tauri build`. Сборка APK для ARM64: `npm run tauri android build -- --apk --target aarch64`; для других архитектур нужны соответствующие Rust targets и параметры Tauri.

Релизная подпись Android требует собственного ключа и настроек. Ключи и локальные конфигурации нельзя добавлять в Git. Наличие инструментов само по себе не означает, что сборка проверена: результат проверки каждой сборки фиксируется отдельно.
