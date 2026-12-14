# Microsoft Store package

HatchZip as an MSIX package for the Microsoft Store: the same desktop app
and command line as the free downloads, signed by Microsoft and updated by
the Store. The GitHub downloads stay exactly as they are.

| Partner Center | Value |
|---|---|
| Package/Identity/Name | `Xevrion.HatchZip` |
| Package/Identity/Publisher | `CN=90A90904-C059-4724-9BFA-A42633C34A4E` |
| Package/Properties/PublisherDisplayName | `Xevrion` |
| Package family name | `Xevrion.HatchZip_9vj4cx5bt0vww` |
| Store ID | `9N7B59N6WPKC` |
| Store page | https://apps.microsoft.com/detail/9N7B59N6WPKC |

The name "HatchZip" is reserved for this account, and the reservation
lapses unless an app is submitted under it within three months.

| File | What it is |
|---|---|
| `AppxManifest.xml` | The package manifest, with the identity Partner Center gave HatchZip |
| `Assets/` | The logos, rendered from `assets/icon` by `make-assets.py` |
| `make-assets.py` | Rewrites `Assets/` (needs `rsvg-convert`; uses `oxipng` if present) |
| `build-msix.ps1` | Builds `dist\HatchZip-x64.msix` and `dist\HatchZip-x64.msixupload` |
| `test-msix.ps1` | Installs a test-signed package, runs the CLI through its aliases, removes it |
| `listing.md` | Draft of the Store listing, in English and Simplified Chinese |

## Building

The `msstore` workflow (`.github/workflows/msstore.yml`) builds and tests the
package on every `v*` tag, on pull requests that change this folder, and when
run by hand. It needs no secrets. It builds the programs from a release
tag's source (the pushed tag, the `release` input, or else the latest
release), with this folder as it is on the run's own commit. Its artifact, `msstore-<version>`, holds:

- `HatchZip-x64.msixupload`, the file to upload in Partner Center;
- `HatchZip-x64.msix`, the same package unzipped;
- `HatchZip-x64-test.msix` and `HatchZip-x64-test.cer`, the package signed with
  a throwaway certificate made for that run, for trying it on a Windows PC.

By hand, on Windows with the Windows SDK, from the folder the MSI is built
from (see [../README.md](../README.md)):

```powershell
cargo build --release --locked -p hatchzip -p hatchzip-gui --features rar
# stage dist\payload as the msstore workflow does, then:
packaging\msstore\build-msix.ps1 dist\payload 0.1.14 -TestCertificate
packaging\msstore\test-msix.ps1 dist\HatchZip-x64-test.msix dist\HatchZip-x64-test.cer 0.1.14
```

To try the test package on a PC, in an administrator PowerShell:

```powershell
Import-Certificate -FilePath HatchZip-x64-test.cer -CertStoreLocation Cert:\LocalMachine\TrustedPeople
Add-AppxPackage HatchZip-x64-test.msix
```

The certificate is self-signed and only trusted for installing packages
(`TrustedPeople`); remove it afterwards in `certlm.msc`.

### Version numbers

The Store wants four numbers with the first above 0, and keeps the fourth
for itself. `build-msix.ps1` adds 1 to the first: 0.1.14 is packaged as
1.1.14.0 and 1.0.0 will be 2.0.0.0, so each release is higher than the last
and the Store offers it as an update.

### Logos

`make-assets.py` places the 16 px grid icon at a multiple of 16 px on a
whole pixel inside each logo, so the edges stay sharp, and uses the 16 and
24 px drawings for those sizes. `build-msix.ps1` runs MakePri, which maps
`Assets\StoreLogo.png` and the rest to the `scale-*` and `targetsize-*`
files.

## What the package declares

- **One application**, `hatchzip-gui.exe`, with the Start menu entry.
- **The command line** through the app execution aliases `hatchzip` and
  `hz`, which Windows puts in `%LOCALAPPDATA%\Microsoft\WindowsApps`, already
  on every user's PATH. The alias extension sits on the app's Application
  but names `hatchzip.exe` as its `Executable`, the way Windows Terminal's
  `wt.exe` alias does, and declares `desktop4:Subsystem="console"` so it runs
  in the terminal it's typed in.
  [uap5:Extension](https://learn.microsoft.com/en-us/uwp/schemas/appxpackage/uapmanifestschema/element-uap5-extension),
  [uap5:AppExecutionAlias](https://learn.microsoft.com/en-us/uwp/schemas/appxpackage/uapmanifestschema/element-uap5-appexecutionalias)
- **No second application.** The first version gave `hatchzip.exe` its own
  Application with `AppListEntry="none"`. Partner Center refused that upload
  on 2026-12-10: "The package file HatchZip-x64.msix specifies a headless
  app. You don't have permission to create a headless app." Allowing it
  takes a `HeadlessAppBypass` waiver from Microsoft. `build-msix.ps1` now
  refuses a manifest with `AppListEntry="none"`.
- **A file type association** for every type in `crates/shell`'s list, with
  the five right-click entries the free build's Settings window adds. They
  run the same command lines. On Windows 11 they appear under "Show more
  options", like the free build's.
- **`runFullTrust`**, the only capability. A full-trust desktop app reads and
  writes anywhere the user can through the Win32 file APIs, including the
  truncation and hole punching that give the archive's space back.
  `broadFileSystemAccess` isn't needed: it only applies to the UWP
  `Windows.Storage` APIs.

### How the app behaves in the package

The GUI checks for a package identity (`GetCurrentPackageFullName`) when
it starts, and when it has one:

- **Settings, "Show in the Explorer context menu"** is hidden. It writes
  `HKCU\Software\Classes`, which Windows redirects into a private copy for
  packaged apps, so it would have no visible effect; the package's own
  right-click entries take its place.
- **Help, Check for updates** opens HatchZip's page in the Store app
  (`ms-windows-store://pdp/?ProductId=9N7B59N6WPKC`) instead of a GitHub
  download. The Store updates the app, and its policy doesn't allow
  updates from anywhere else.

These changes are in the programs, so a package shows them only once it
is built from a release that has them.

### Known gaps in the Store build

- **No Pack with HatchZip on folders.** A package can only add a
  right-click entry on folders through `desktop4:FileExplorerContextMenus`,
  which needs a COM `IExplorerCommand` handler; file type associations
  cover files only. The free build's registry entry for folders
  (`crates/shell`) is not written either, since the Settings switch is
  hidden. File, Pack a folder… in the app works as in the free build.
  [Add a File Explorer context menu command to a packaged desktop app](https://learn.microsoft.com/en-us/windows/apps/desktop/modernize/integrate-packaged-app-with-file-explorer)
- **AppData.** New files the app creates under `%APPDATA%` and
  `%LOCALAPPDATA%` go to a per-package folder that is deleted on uninstall;
  files the free build already wrote there are read and changed in place.

## Microsoft's rules, as checked on 2026-12-10

Each point is from the page linked next to it, read on that date.

### Packaging

- A desktop app is packaged with a hand-written manifest when Visual Studio
  isn't used; target-size and scale assets need a `resources.pri` made with
  MakePri.
  [Manual conversion](https://learn.microsoft.com/en-us/windows/msix/desktop/desktop-to-uwp-manual-conversion)
- MakeAppx validates the manifest against the schema and fails with line and
  column numbers on anything wrong; it doesn't make an `.msixupload`.
  [Capability declarations](https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/app-capability-declarations),
  [MakeAppx](https://learn.microsoft.com/en-us/windows/msix/package/create-app-package-with-makeappx-tool)
- An `.msixupload` is the package (plus an optional `.appxsym` of symbols for
  crash reports) zipped and renamed.
  [Packaging UWP apps, create your app package upload file manually](https://learn.microsoft.com/en-us/windows/msix/package/packaging-uwp-apps)
- Package versions: four numbers, the first not 0, the last left at 0 for the
  Store. Packages up to 25 GB.
  [App package requirements](https://learn.microsoft.com/en-us/windows/apps/publish/publish-your-app/msix/app-package-requirements)
- App execution aliases (`uap3`/`uap5` `AppExecutionAlias`) and file type
  associations with custom verbs and `Parameters`.
  [Integrate your desktop app with Windows](https://learn.microsoft.com/en-us/windows/apps/desktop/modernize/desktop-to-uwp-extensions)
- Registry and AppData virtualization for packaged desktop apps.
  [Flexible virtualization](https://learn.microsoft.com/en-us/windows/msix/desktop/flexible-virtualization)
- The Windows App Certification Kit is deprecated; Partner Center runs the
  certification itself on upload, so CI doesn't run it.
  [Packaging UWP apps](https://learn.microsoft.com/en-us/windows/msix/package/packaging-uwp-apps)

### Signing

- The Store re-signs MSIX packages with a Microsoft certificate after they
  pass certification. No certificate, token or HSM is needed to submit, and
  any existing signature is replaced. (MSI and EXE installers are not
  re-signed, which is why this is an MSIX and not the existing MSI.)
  [App package requirements, code signing](https://learn.microsoft.com/en-us/windows/apps/publish/publish-your-app/msix/app-package-requirements#code-signing-for-microsoft-store-submissions)

### Account and money

- **Registration fee: none.** Individual and company accounts opened through
  [storedeveloper.microsoft.com](https://storedeveloper.microsoft.com) pay no
  fee (it was 19 USD for individuals before); signing in through Partner
  Center or Visual Studio shows the old flow. Individuals verify with a
  government ID and a selfie.
  [Open a developer account](https://learn.microsoft.com/en-us/windows/apps/publish/partner-center/open-a-developer-account),
  [What's new for individual developers](https://github.com/MicrosoftDocs/windows-dev-docs/blob/docs/hub/apps/publish/whats-new-individual-developer.md)
- **Which account type.** Microsoft describes the individual account as for
  developers "whose distribution of apps through the Store is not in relation
  to their business, trade, or profession", and the company account as for
  developers whose distribution is, including independent developers and
  freelancers; a company account needs a registered legal entity. An
  individual account can't be changed into a company one later.
  [Open a developer account](https://learn.microsoft.com/en-us/windows/apps/publish/partner-center/open-a-developer-account)
- **Store fee: 15%** of net receipts for apps (12% for games) sold through
  Microsoft's commerce.
  [App Developer Agreement](https://learn.microsoft.com/en-us/legal/windows/agreements/app-developer-agreement),
  version 8.11, section 6(b), effective 17 April 2026.
- **Payouts in India: supported** for the Microsoft Store, by bank transfer
  or PayPal. The payout threshold is 50 USD. Bank and tax details go in
  Partner Center, Account settings, Payout and tax profile.
  [Payment thresholds, methods and time frames](https://learn.microsoft.com/en-us/partner-center/marketplace-offers/payment-thresholds-methods-timeframes),
  [Manage your account FAQ](https://github.com/MicrosoftDocs/windows-dev-docs/blob/docs/hub/apps/publish/faq/manage-your-account.md)

### Price and trial

- **Price tiers** start at 0.99 USD and go up in steps (1.09, 1.19, ...); a
  tier sets matching prices in every market, and single markets can be
  overridden with another tier or a free-form local price.
  [Set and schedule app pricing](https://learn.microsoft.com/en-us/windows/apps/publish/publish-your-app/msix/schedule-pricing-changes)
- **Free trial:** none by default; time-limited (1, 7, 15 or 30 days) or
  unlimited. [Pricing and availability](https://learn.microsoft.com/en-us/windows/apps/publish/publish-your-app/msix/price-and-availability)
  When a time-limited trial has expired, the app doesn't start and Windows
  offers to buy it. [Implement a trial version](https://learn.microsoft.com/en-us/windows/uwp/monetize/implement-a-trial-version-of-your-app)
  HatchZip has no trial code, so during the trial it is the full app; that
  hasn't been tried with a real Store listing yet.

### Capabilities and review

- A full-trust (medium integrity) desktop app must declare the
  `runFullTrust` restricted capability.
  [Capability declarations](https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/app-capability-declarations)
- **Restricted capabilities get extra review.** When the upload declares
  one, Partner Center asks on the Submission options page how the app uses
  each, and testers review the answer, which "may add some additional time"
  to certification. Approval generally carries over to updates unless a new
  capability is added. The text to paste is in `listing.md`.
  [Restricted capability approval process](https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/app-capability-declarations#restricted-capability-approval-process)
- `broadFileSystemAccess` is for the `Windows.Storage` APIs only, and needs
  its own justification. HatchZip doesn't declare it.
  [Capability declarations](https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/app-capability-declarations)

### Listing

- Age rating: an IARC questionnaire in the submission.
  [Age ratings](https://learn.microsoft.com/en-us/windows/apps/publish/publish-your-app/msix/age-ratings)
- Screenshots: at least one, PNG, desktop 1366 x 768 or larger, up to 10.
  [Screenshots and images](https://learn.microsoft.com/en-us/windows/apps/publish/publish-your-app/msix/screenshots-and-images)
