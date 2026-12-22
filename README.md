<p align="center">
  <img src="packaging/icons/dataforge.svg" alt="Dataforge logo" width="128">
</p>

<h1 align="center">Dataforge</h1>

輕量、快速的原生資料庫管理工具，支援 macOS、Windows 與 Linux。以 Rust 和 [GPUI Kit](https://gpui-kit.com/) 開發。

支援 **MySQL 5.7+**、**MariaDB 10.6+**、**PostgreSQL 12+**、**SQLite**。

![Dataforge 主畫面](.github/screenshot.png)

## 功能

- 管理多組連線，可放進資料夾、拖曳排列順序、加顏色標籤；密碼存在系統鑰匙圈
- 樹狀瀏覽資料庫與資料表，分頁檢視資料，可篩選、排序與挑選顯示的欄位
- SQL 編輯器有語法高亮與自動完成（關鍵字、資料表、欄位），查詢結果邊收邊顯示，大量資料也不卡
- 唯讀連線，以及危險語句（例如：沒有 WHERE 的 UPDATE / DELETE、DROP）執行前確認，避免誤改正式環境
- 儲存常用查詢、保留查詢歷史，快速搜尋資料表與查詢
- 以樹狀圖檢視查詢計畫（EXPLAIN）：各步驟的列數、成本或實際耗時與佔比，並標出全表掃描、列數估計偏差等常見問題

## 安裝

到 [Releases](https://github.com/Adam7066/Dataforge/releases) 下載對應平台的檔案。Linux 只支援 Wayland 桌面，需要 Vulkan 驅動程式；要記住連線密碼的話，需要 GNOME Keyring 或 KWallet（GNOME、KDE 通常已內建）。

### macOS

需要 macOS 11 以上與 Apple Silicon。解壓縮 `dataforge-0.1.0-macos-arm64.zip`，把 `Dataforge.app` 拖到「應用程式」資料夾。

目前沒有 Apple 開發者簽章，首次開啟會被系統擋下：先開啟一次並關閉警告，再到「系統設定 → 隱私權與安全性」按「強制打開」。也可以在終端機移除下載檔案的隔離標記，之後就能直接開啟：

```sh
xattr -dr com.apple.quarantine /Applications/Dataforge.app
```

### Windows

需要 64 位元（x64）Windows。解壓縮 `dataforge-0.1.0-windows-amd64.zip`，執行裡面的 `Dataforge.exe`，不需要安裝。

目前沒有數位簽章，首次開啟時如果出現 SmartScreen 警告，按「其他資訊 → 仍要執行」。

### Arch Linux

```sh
curl -LO https://github.com/Adam7066/Dataforge/releases/download/v0.1.0/dataforge-0.1.0-1-x86_64.pkg.tar.zst
sudo pacman -U ./dataforge-0.1.0-1-x86_64.pkg.tar.zst
```

如果 pacman 請你選 Vulkan 驅動：Intel 選 `vulkan-intel`、AMD 選 `vulkan-radeon`、NVIDIA 選 `nvidia-utils`。更新時下載新版本的檔案，再用同樣的方式安裝；移除用 `sudo pacman -R dataforge`。

### 其他 Linux 發行版

```sh
tar xzf dataforge-0.1.0-linux-x86_64.tar.gz
./dataforge-0.1.0/install.sh   # 安裝到 ~/.local
```

## 從原始碼建置

需要 [Rust](https://rustup.rs/)。專案用 `rust-toolchain.toml` 鎖定版本，rustup 會自動安裝對應的工具鏈。

- **macOS**：需要 Xcode Command Line Tools（`xcode-select --install`）
- **Windows**：需要 [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/)，安裝時勾選「使用 C++ 的桌面開發」
- **Linux**：只支援 Wayland（不支援 X11）；需要 Vulkan 驅動程式；要記住密碼的話，需要 GNOME Keyring 或 KWallet。
  - Debian / Ubuntu 編譯需要的套件：
    ```sh
    sudo apt install -y build-essential pkg-config libfontconfig-dev \
      libwayland-dev libxkbcommon-dev libvulkan1
    ```
  - Arch Linux 編譯需要的套件：
    ```sh
    sudo pacman -S --needed base-devel fontconfig wayland libxkbcommon \
      vulkan-icd-loader
    ```

```sh
git clone https://github.com/Adam7066/Dataforge.git
cd Dataforge
cargo run -p dataforge-app --release
```

要打包成可安裝的 App，在對應的平台上執行，產出會放在 `target/package/`：

- **macOS** 產生 `Dataforge.app` 與 zip
  - `scripts/package-macos.sh`
- **Linux** 產生含安裝腳本的 tar.gz
  - `scripts/package-linux.sh`（執行檔需要建置機器的 glibc 版本，發布用的版本請改用 `scripts/package-linux-docker.sh`，在 Ubuntu 22.04 容器裡建置，需要 Docker）
- **Arch Linux** 產生 pacman 套件，從目前版本的 git tag 建置
  - `cd packaging/arch && makepkg`（加上 `-si` 會直接安裝）
- **Windows** 產生含 `Dataforge.exe` 的 zip
  - `powershell -ExecutionPolicy Bypass -File scripts\package-windows.ps1`

## 授權

本專案以 [MIT License](LICENSE) 授權。
