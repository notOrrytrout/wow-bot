# Windows x64 test guide

Use a private test realm and a dedicated test account. The offline checks work without a realm, account or game data.

## Get the programs

Open [Windows x64 builds](https://github.com/notOrrytrout/wow-bot/actions/workflows/windows.yml). Select a successful run for the desired main commit. Download the `wow-bot-windows-x64` artifact within seven days and extract it into a new folder. Check `REVISION.txt`. Open PowerShell in that folder.

If the artifact is unavailable, install Git, stable Rust for x64 MSVC, and Visual Studio Build Tools with Desktop development with C++ and the Windows SDK. In PowerShell, run these commands from a source checkout. Stop on a build error.

```powershell
cargo build --release --locked -p wow-bot-supervisor -p wow-bot-worker -p wowctl
if ($LASTEXITCODE -ne 0) { throw 'Build failed' }
Copy-Item -Path config.example.toml,bots.example.toml -Destination .\target\release
Set-Location .\target\release
```

## Check the installation offline

Use the folder that contains all three programs for the rest of this guide. Set the data root in each PowerShell window, including after a restart.

```powershell
$env:WOW_BOT_HOME = Join-Path $env:LOCALAPPDATA 'WoWBot'
New-Item -ItemType Directory -Force -Path $env:WOW_BOT_HOME | Out-Null
.\wowctl.exe capabilities --json
.\wow-bot-supervisor.exe --help
```

Expect `local_ipc` to be false. The Windows x64 workflow checks all workspace targets and builds all three programs; it also runs supervisor and worker lifecycle fixtures offline. These checks do not establish live realm compatibility. Keep the three programs together. A missing DLL or a failed command must be resolved before you connect. Use the matching build from the same run.

## Configure one account

Copy the examples once. Keep your existing settings when you update the programs.

```powershell
foreach ($name in 'config','bots') {
    $file = Join-Path $env:WOW_BOT_HOME "$name.toml"
    if (!(Test-Path -LiteralPath $file)) { Copy-Item ".\$name.example.toml" $file }
    notepad.exe $file
}
```

1. Set `data_dir` in config.toml to your AzerothCore runtime data. Use a TOML literal string, for example `data_dir = 'D:\AzerothCore\data'`. Check that dbc, maps, vmaps and mmaps each contain files. The bot stores its own files in WOW_BOT_HOME.
2. Check the server host, realm name and ports. The example uses local auth and world services on 3724 and 8085. The player listeners use 3725 and 8086. The transparent listener defaults to 8088. Keep the test machine on a trusted network.
3. Set username and character in bots.toml. Keep the matching account IDs and password_env. The single account in the example uses lane 1. Replace 1 in the commands if your roster differs.
4. Save as UTF-8. The TOML reader also accepts UTF-16LE with a byte order mark. Keep settings and logs in a private user folder. The program does not set Windows access control lists. Do not share credentials, raw logs or runtime data.

If you have an approved transport catalog, copy it to WOW_BOT_HOME as transports.json. Without it the worker disables transport traversal.

## Start a private test

Check that the private servers are running. Run this block in the same PowerShell window. It requests the password for this process and removes the variable when the supervisor exits.

```powershell
$secret = Read-Host 'Test account password' -AsSecureString
try {
    $env:WOW_TEST_PASSWORD = [System.Net.NetworkCredential]::new('', $secret).Password
    .\wow-bot-supervisor.exe --config "$env:WOW_BOT_HOME\config.toml" --worker-bin ".\wow-bot-worker.exe"
} finally {
    Remove-Item Env:WOW_TEST_PASSWORD -ErrorAction SilentlyContinue
    $secret.Dispose()
}
```

Use the interactive supervisor terminal for `.bot help` and `.bot status`. Check the selected character before selecting a mission with `.bot quest`. Use `.bot off` to disable bot control and `.bot on` to resume the retained mission. Press Ctrl+C to close the supervisor.

For in-game commands, follow the [player login instructions](../RUNNING.md#connect-a-player-for-in-game-commands). In a second PowerShell window with the same data root, run `.\wowctl.exe connection status 1 --json`. The check uses a local file and works without a Unix socket.

## Review the run

Open another PowerShell window in the program folder. These commands read retained files. They can run while the supervisor writes logs.

```powershell
$env:WOW_BOT_HOME = Join-Path $env:LOCALAPPDATA 'WoWBot'
.\wowctl.exe movement quality 1 --json
.\wowctl.exe movement interruptions 1 --json
.\wowctl.exe movement turns 1 --json
.\wowctl.exe movement terrain 1 --json
.\wowctl.exe movement transitions 1 --json
.\wowctl.exe progress report 1 --json
.\wowctl.exe survival decisions 1 --json
```

Check the data root, numeric lane and run ID if evidence is missing. Use `--run ID` to select an older run. Windows has no Unix operator socket. Live wowctl controls, debug action submission and live configuration queries are unavailable. Use the terminal for control. Configuration inspection that requires Unix file permissions is also unavailable.

For movement testing, watch from another character. Record the revision, route, approximate time, visible stops, slope behavior and approach to the NPC. Check the [movement guide](https://github.com/notOrrytrout/wow-bot/blob/main/docs/MOVEMENT_QUALITY.md) before interpreting the results.

## Check an empty weapon slot

Use the current lane number. These commands work with saved observations from the updated worker.

```powershell
.\wowctl.exe equipment status 1 --offline --json
.\wowctl.exe equipment explain 49778 --offline --lane 1 --json
.\wowctl.exe equipment history 1 --offline --json
```

For a warrior, check the skill rank and the most recent observed slot 15. Compare the selected item with the later observed item. See the [equipment reference](https://github.com/notOrrytrout/wow-bot/blob/main/docs/WOWCTL.md#equipment-and-unarmed-warrior-recovery) for retry and budget rules.
