# Microsoft Store listing draft

Text to paste into Partner Center for the HatchZip submission. Everything in
it is true of the app today; check it again against the README before each
submission that changes the app's features.

## Product

- Name: HatchZip (reserved)
- Store ID: 9N7B59N6WPKC
- Store page: https://apps.microsoft.com/detail/9N7B59N6WPKC (live once the
  first submission passes certification)
- Package identity: `Xevrion.HatchZip`, publisher
  `CN=90A90904-C059-4724-9BFA-A42633C34A4E`, display name `Xevrion`, family
  name `Xevrion.HatchZip_9vj4cx5bt0vww`. Already in `AppxManifest.xml`.
- Account: individual.

## Category

Utilities & tools. Secondary: Productivity.

## Description (English)

> Extract huge archives without needing double the space.
>
> Extracting a 180 GB archive that unpacks to 200 GB normally needs 380 GB free, because the archive and everything extracted from it have to exist at the same time. HatchZip needs a little over 200 GB. It extracts the archive from the end and cuts each finished part off the archive file as it goes, so the space the archive gives back is reused for the next files.
>
> - Reads ZIP (including ZIP64 and self-extracting .exe), 7z, RAR 4 and 5, tar, .tar.gz, .tar.bz2, .tar.xz, .tar.zst, and split archives (.001, .part1.rar, .z01).
> - Tells you whether the files will fit before it changes anything, and keeps 2 GB of free space the whole way through.
> - Can be stopped, or crash, at any moment and pick up where it left off.
> - Checks every file's CRC as it goes; a damaged file stops the extraction and stays in the archive.
> - Can also extract normally and keep the archive, extract only the files you pick, or test an archive without writing anything.
> - Right-click an archive in File Explorer and choose Extract here with HatchZip (under Show more options on Windows 11), or open it in the app.
> - Includes the hatchzip command line tool (also as hz) for scripts and terminals.
> - No network access, no telemetry, no accounts.
>
> HatchZip is open source (MIT or Apache-2.0) and free to download from hatchzip.dev. The Microsoft Store version is the same app, signed by Microsoft and kept up to date by the Store. Buying it here supports its development.

## Description (Simplified Chinese)

Terms follow the app's zh_CN catalog and site/zh.html.

> 解压超大压缩包，无需双倍磁盘空间。
>
> 一个 180 GB、解压后为 200 GB 的压缩包，通常需要 380 GB 可用空间，因为压缩包和解压出的文件必须同时存在。HatchZip 只需略多于 200 GB：它从压缩包末尾开始解压，每解压完一部分，就把这一部分从压缩包文件中截掉，边解压边删除，空间也随之释放。
>
> - 支持 ZIP（包括 ZIP64 和自解压 .exe 文件）、7z、RAR 4 和 RAR 5、tar、.tar.gz、.tar.bz2、.tar.xz、.tar.zst，以及分卷压缩包（.001、.part1.rar、.z01）。
> - 在开始解压前先检查能否放得下，并在整个过程中预留 2 GB 可用空间。
> - 随时可以停止，即使中途崩溃也不要紧，再次运行会从中断处继续。
> - 解压时逐个检查文件的 CRC；遇到损坏的文件会停止解压，该文件仍保留在压缩包中。
> - 也可以常规解压并保留压缩包、只解压选中的文件，或在不写入任何内容的情况下测试压缩包。
> - 在文件资源管理器中右键点击压缩包，选择 Extract here with HatchZip（在 Windows 11 上位于“显示更多选项”中），或在应用中打开它。
> - 附带 hatchzip 命令行工具（也可用简短的 hz），适用于脚本和终端。
> - 不使用网络，没有遥测，无需账户。
>
> HatchZip 是开源软件（MIT 或 Apache-2.0 许可），可在 hatchzip.dev 免费下载。Microsoft Store 版本是同一个应用，由 Microsoft 签名，并由 Store 自动更新。在这里购买可以支持它的开发。

The right-click entries are English in every language: the package
declares them without translations. Translating them means adding a
`resources.pri` string table; not done yet.

## Short feature list (up to 20, one line each)

1. Extracts in place: needs room for the files, not the archive too
2. ZIP, 7z, RAR, tar and split archives
3. Checks the space before it starts
4. Resumes after a stop or crash
5. Checks every file's CRC
6. Right-click Extract here in File Explorer
7. Command line tool included
8. No network access, no telemetry

## What's different from the free GitHub build

Put this in the description (it is, in the last paragraph above) and in the
FAQ on the site if one is added:

- **Signed by Microsoft.** The Store signs the package, and Windows installs
  it like any other Store app. The GitHub downloads for Windows are not code
  signed yet.
- **Updates through the Store**, automatically, like any Store app.
- **Supports the developer.** Every feature is in both; nothing is held back
  from the free build, and nothing will be.

## Price and trial (decided)

- **Base price: 9.99 USD tier.** In Partner Center, Pricing and
  availability, Base price, pick the 9.99 USD tier. After the 15% Store fee
  that leaves about 8.49 USD per sale, before taxes.
- **Per-market prices**, set in the same section: select a market, Create,
  then pick a tier or enter a free-form price in the local currency (a
  free-form price is for one market at a time, not a market group).
  [Set and schedule app pricing](https://learn.microsoft.com/en-us/windows/apps/publish/publish-your-app/msix/schedule-pricing-changes)
  - India: about ₹199. Pick the nearest tier the list offers, or enter 199
    as a free-form INR price.
  - China: about ¥39. Pick the nearest tier, or enter 39 as a free-form CNY
    price.
  - Then use "Review price per market" to check what every other market got
    from the 9.99 USD tier.
- **Free trial: 7 days, time-limited.** Free trial dropdown, 7 days.
  HatchZip has no trial code, so the trial is the whole app; when it ends
  Windows offers to buy it. That hasn't been tried with a real listing yet;
  see the README.
- Don't put the app on sale at launch; keep that for later.

### Check after launch

Nobody has seen either of these yet, so don't claim them anywhere until
someone has:

- [ ] Open https://apps.microsoft.com/detail/9N7B59N6WPKC from a Microsoft
  account set to India, and check that the price shows in rupees and that
  the purchase dialog offers local payment methods (UPI, cards).
- [ ] The same from an account set to China: price in yuan, and Alipay
  offered.
- [ ] Note what each one actually showed, with a screenshot, next to this
  list.

## Screenshots

PNG, 1366 x 768 or larger, at least one, up to 10. Take them on Windows 11 at
100% scaling, light theme first, then the same in dark:

1. The main window with a large archive open: the folder tree with sizes and
   the space check saying it fits in place.
2. Extraction in progress: the progress window with the archive shrinking.
3. The finished screen.
4. File Explorer's right-click menu (Show more options) with the HatchZip
   entries on a .zip.
5. Settings, General.
6. Windows Terminal running `hatchzip check game.zip` and `hatchzip extract game.zip`.
7. The main window in Simplified Chinese (for the zh-CN listing).

### Ready to upload

`screenshots/` has seven, each 1366 x 768. They are the app's own windows
as the `screenshots` workflow drew them on its Windows runner (run
48389850649, the `screenshots-windows-2025` artifact), unedited, centred on
a plain background with a 1 px border:

| File | Shows | Listing |
|---|---|---|
| `01-main-opened-en-light.png` | Archive open, space check: sufficient | English |
| `02-main-running-en-light.png` | Extraction in progress, archive remaining | English |
| `03-main-done-en-light.png` | Extraction complete, archive removed | English |
| `04-task-running-en-light.png` | The small progress window right-click entries open | English |
| `05-settings-general-en-light.png` | Settings, General | English |
| `06-main-opened-en-dark.png` | Archive open, dark theme | English |
| `07-main-opened-zh_CN-light.png` | Archive open, Simplified Chinese | Chinese (Simplified) |

What they don't show yet:
- The example is the workflow's small test archive (`northwind.zip`, 1.9 MB),
  not a large game download.
- The "Extract to" field shows the runner's temporary folder.
- Shots 4 (Explorer menu) and 6 (terminal) from the list above need a real
  Windows desktop.

Replace them with real ones when a Windows PC is at hand.

## Store logo

The listing uses the package's logos (`Assets/`) unless others are uploaded
on the Store listing page; `Assets/StoreLogo.scale-400.png` is 200 x 200.

## Privacy policy URL

https://hatchzip.dev/code-signing.html#privacy

(The site's privacy policy: no network code, no telemetry, no accounts; the
two Help links open in the browser.)

## Support contact and website

- Website: https://hatchzip.dev
- Support: https://github.com/xevrion/hatchzip/issues

## Age rating (IARC questionnaire)

Category: **app (not a game)**, utility. Answers:

| Question topic | Answer |
|---|---|
| Violence, blood, fear, sexual content, nudity, crude humour | No |
| Strong language, discrimination | No |
| Drugs, alcohol, tobacco | No |
| Gambling or simulated gambling | No |
| Users can interact or exchange content with each other | No |
| Shares the user's location | No |
| Digital purchases inside the app | No |
| Unrestricted internet access or a web browser inside the app | No (two Help links open the system browser) |
| Collects personal information | No |

Expected result: suitable for all ages (Everyone / 3+ / PEGI 3).

## Submission options: restricted capability (runFullTrust)

Partner Center asks why the package declares `runFullTrust`. Paste:

> HatchZip is a Win32 desktop app (Rust) packaged as MSIX, not a UWP app. runFullTrust is needed to run its two executables: the desktop app and the hatchzip command line tool, which the package exposes as an app execution alias. It extracts archives that the user chooses, from and to folders the user chooses, through the standard Win32 file APIs, and frees the archive's disk space as it extracts by truncating the archive file. It has no networking code and collects no data. The source is public at https://github.com/xevrion/hatchzip.

## Notes for certification

> To test: right-click any .zip in File Explorer, Show more options, HatchZip entries, Extract here with HatchZip. The archive is extracted next to itself and removed as it goes. Use "Extract here with HatchZip (keep archive)" to keep it. In a terminal, "hatchzip --help" shows the command line tool. No account or sign-in is needed.
