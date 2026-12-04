# MioCube Windows sharing registration

Build the Windows NSH host and `miocube_share_shell.dll` for x64. Embed
`app.manifest` as the host's PE application manifest so direct launches have the
same identity as system activation. Put both binaries in one deployment folder.

For local development on Windows 10 build 19041 or later, with Developer Mode
already enabled, run as the interactive user:

```powershell
& .\install.ps1 -InstallDirectory 'C:\path\to\MioCube'
```

The script copies this manifest and its existing-icon derivatives beside the
binaries and registers that external location for the current user. Keep the
folder in place while registered. This is unsigned development registration;
ordinary distribution requires a signed identity package from the same manifest.
The script does not alter Developer Mode or certificate trust.

The installed identity exposes the system **Share → MioCube** target for files
and an Explorer command for files and directories. The current-user
`AllFilesystemObjects\shell\MioCube.SendFiles` registration also exposes
**发送到 MioCube** in classic menus, using the same `IExplorerCommand` CLSID.
Classic menus load the same DLL through this user's `CLSID\…\InprocServer32`;
the packaged modern menu uses its registered COM surrogate. Installation leaves
the user's classic/modern menu preference unchanged. Both enter
the same MioCube device selector. Use Explorer's registered command when its
system share source does not offer folders. Test a PDF with MioCube closed, then
with its node already running, and verify the received file on the chosen device.
Also test multi-selection and a directory containing an empty subdirectory.

`install.ps1` prints the `AppUserModelId`. It can be used to open the installed app:

```powershell
explorer.exe "shell:AppsFolder\<AppUserModelId>"
```

To hand off files or directories to an isolated `--data-dir <dir>` host without
touching the default profile's `\\.\pipe\MioCube.Share.<SID>` pipe, invoke the
same executable with a profile-scoped `--share` command (which uses
`\\.\pipe\MioCube.Share.<SID>.<profile>`):

```powershell
& .\MioCube-Onboarding.exe --data-dir 'C:\path\to\profile-dir' --share 'C:\path\to\file.pdf' 'C:\path\to\folder'
```

To remove this user's sharing and Explorer registration:

```powershell
& .\uninstall.ps1
```

This removes both the identity and its current-user classic menu registration,
and retains the deployment files and MioCube node data.

Manifest sources: [external-location identity](https://learn.microsoft.com/en-us/windows/apps/desktop/modernize/grant-identity-to-nonpackaged-apps),
[share target](https://learn.microsoft.com/en-us/uwp/schemas/appxpackage/uapmanifestschema/element-uap-sharetarget),
and [Explorer command](https://learn.microsoft.com/en-us/windows/apps/desktop/modernize/integrate-packaged-app-with-file-explorer).
