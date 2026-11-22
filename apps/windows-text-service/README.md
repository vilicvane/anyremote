# AnyRemote Windows text service

Internal Windows TSF text-service DLL and explicit lab installer. The DLL uses the
formal `anyremote-windows-text` service implementation; it does not link research
code. This is the remote text endpoint, not a client-side IME or candidate UI.

The installer verifies the machine name reported by Windows and runs only on
the dedicated `ANYREMOTE-LAB`, `ANYREMOTE-A9457` and `ANYREMOTE-VIEW2` VMs. Machine
registration requires administrator privileges. User enablement is a separate
operation that must run as the target interactive user, including when elevation
uses a different administrator account.

```powershell
# Administrator, with this build's absolute DLL path and a new ownership record:
anyremote-windows-text-service install --dll C:\artifacts\text\anyremote_windows_text_tip.dll --record C:\artifacts\text\installation.json

# Target interactive user; never changes the user's default input profile:
anyremote-windows-text-service enable --record C:\artifacts\text\installation.json

# After stopping the owned test applications, target user then administrator:
anyremote-windows-text-service disable --record C:\artifacts\text\installation.json
anyremote-windows-text-service uninstall --record C:\artifacts\text\installation.json
```

Keep deployed binaries, ownership records and logs under the ignored lab
`artifacts/` tree. Installation writes and flushes a new record before changing
registration. The record contains the exact class, profile, DLL, language IDs and
an installation GUID. Existing machine class/TIP registrations and current-user
COM overrides are rejected; creation of the machine COM key also checks the native
creation disposition to avoid opening and overwriting an existing class.

Windows may retain a user's disabled profile preference after component removal.
Reinstallation accepts only this component's exact HKCU language/profile subtree
with `Enable` as a zero DWORD and no other values or nested keys. Empty container
keys are harmless. Enabled preferences, another profile and unrecognized data
still stop installation. Inspection is read-only and bounded; these settings
belong to the user, are not claimed by the machine ownership record, and are never
deleted by the installer. This distinction follows the current-user scope of
[`EnableLanguageProfile`](https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfinputprocessorprofiles-enablelanguageprofile).

Uninstall verifies the ownership marker and DLL path, rejects unrecorded profiles,
and removes only this component's recorded profile and fixed category memberships.
An installation failure attempts each affected cleanup stage; an incomplete
cleanup is an error and keeps the ownership record and marker for diagnosis.
Records remain after successful uninstall as deployment evidence. Enable/disable
restores the previous flags if a later language fails, reporting any rollback
failure. It does not activate a profile or select a new system/user default.
After `disable` and `uninstall`, use a fresh record for another `install`; the
disabled user preference can remain in place. Repeat `enable` explicitly as the
target interactive user when the new installation should be usable.
The installer verifies language profiles against the machine registration and
TSF. This also covers installed languages omitted from the current user's
`GetLanguageList` after a previous disable.

Build and static checks are separate from native deployment acceptance. The
owned-VM scenario is [Test-RemoteText.ps1](../../scripts/Test-RemoteText.ps1); it
must observe the actual target text/composition state, not just a protocol reply.
