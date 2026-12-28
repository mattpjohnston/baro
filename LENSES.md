# Choosing a view

**Default** opens with a fixed overview of CPU, memory, GPU, storage and network. **Auto** follows the current workload. The four editable presets are Development, Compute, Gaming and Server. Selecting a different lens changes the presentation of the same samples. The HUD remains independent.

Use digits `1` through `9` in either client. The visible order determines the shortcuts. In the terminal, press `v` to open the picker or `V` to cycle. On the desktop, use the sidebar or search the command palette with Ctrl+K or Cmd+K.

Application and project names belong to the shared workload view. A coding session can appear in Default or any suitable custom lens. Development remains an optional preset. [Planned session and task details](docs/DESIGN.md#sessions-and-tasks) follow the selected workload. Keep labels, selected time and targets stable when a new sample arrives.

## Editing lenses

Press `V` on the desktop or `v` in the terminal to try saved views against the current sample. Move with the arrow keys, press Enter to keep the choice or Escape to cancel. On the desktop, `U` undoes the last selection. In the terminal, `u` undoes a preview in the picker. Auto shows which visible rule matched. Run `baro history --explain-auto --json` to query the same rule against retained samples using the current lens file. The explanation describes what Auto would choose now, even if a different lens was active at collection time.

| Interface | Edit a lens | Manage connections |
| --- | --- | --- |
| Desktop | Choose **Manage** or press Ctrl+Shift+M (Cmd+Shift+M on macOS). Select a row and use **New** to copy it or **Edit** to change it. Review the draft and confirm to save. | Select **Manage hosts** or press Tab from the list. Add or edit a host, enter endpoints in priority order separated by commas and choose **Test connection**. |
| Terminal | Press `v` then `m`. Use `n` to create a copy, `e` to edit and Ctrl+P to preview the draft. | Press `h` then `m`. Use `t` to test a saved host or Ctrl+T to test a draft. |
| CLI | Run `baro lenses --help` for operations and see the example below. | Run `baro hosts --help` for operations or `baro hosts check` to check saved connections. |

On the desktop, select a lens and choose the host beside **Set preferred**. Choose Default to clear a host preference. The keyboard equivalents are Shift+P to cycle hosts and P to set the preference. Use Tab to move between draft fields and the arrow keys to cycle choices.

Running monitors refresh saved lenses and hosts live without restarting. Close an open desktop panel or preview to apply deferred lens updates made elsewhere. Editing a saved host’s endpoints reconnects that peer automatically, and removing the active saved host falls back cleanly to `local`. Demo telemetry also uses your local preferences, so changes you confirm in demo mode persist.

## Make a view for a server

Run these commands on the machine where you use the clients. A preferred lens changes how this client displays a host. The remote daemon and other machines’ preferences stay unchanged. To move lenses and per-host choices to another device, use a [settings backup](README.md#back-up-and-move-settings); opt-in sync is [planned](PLAN.md#how-the-workflows-fit-together). Replace `home-lab` with a host label from `baro hosts list` (or a multi-host demo name such as `mac-studio`, `linux-ml`, or `win-gaming`). Use `--local` to target the physical local machine explicitly—even if `hosts.json` also contains a saved host named `local`—or pass `local` when no saved host uses that name.

```sh
baro lenses create "Database" --from Server --filter postgres --sort memory
baro lenses edit "Database" --metrics cpu,memory,storage,network --memory-warning 55
baro lenses move "Database" 1
baro lenses prefer home-lab "Database"
baro lenses prefer --local "Development"
baro lenses list
```

Each running client remembers the last selection per host until exit. Set a host preference to `Default` (for example `baro lenses prefer home-lab Default` or `baro lenses prefer --local Default`) to clear it. Origin-scoped host preferences are stored in `lenses.json` under `peer_hosts`, while legacy `hosts` entries remain readable and are cleaned up automatically when updated or cleared.

## Manage the list

```sh
baro lenses hide Auto
baro lenses hide Gaming
baro lenses show Gaming
baro lenses rename "Database" "Postgres"
baro lenses delete Server
baro lenses restore Server
baro lenses show Auto
baro lenses list --json
```

Default always stays first. Auto, when visible, stays second. Move positions start at 1 among editable lenses and include hidden entries. Hiding a lens keeps its settings and host preferences. A host whose preferred lens is hidden opens in Default. Deletion clears those preferences. Restore adds the factory version of a missing preset at the end and refuses to overwrite an existing name.

## Customize a lens

Use `baro lenses create NAME` to start from Default. Add `--from NAME` to duplicate any fixed view. A new copy starts visible with automatic selection off. Use `baro lenses edit NAME` to change just the options you specify.

| Option | Effect |
| --- | --- |
| `--metrics cpu,memory,gpu,storage,network,frame` | Choose a nonempty subset of subsystem rows, in the standard layout order. Frame timing requires an active provider. |
| `--ribbon true` or `false` | Show or hide the history chart where space allows. The CPU, memory, GPU/frame and storage tracks follow metric visibility. GPU and frame share a slot. |
| `--column io` or `vram` | Set the trailing workload column where it fits. |
| `--group workload` or `process` | Group by session and ancestry or show individual processes. |
| `--sort cpu`, `memory`, `vram`, `io` or `name` | Sort within each attention bucket. Numeric sorts put the largest values first, with a small tolerance for fluctuations during live updates. |
| `--filter TEXT` | Match a case-insensitive substring in the workload label, directory, session tag or process name. Use `--filter ""` to clear it. |
| `--memory-warning N` | Set the warning threshold for the pressure score (out of 100) from 1 to 81. The default is 65. |
| `--cpu-psi-warning N` | Set the CPU PSI “some” warning percentage from 1 to 100 on hosts with PSI. The default is 35. |
| `--when RULE` | Allow Auto to select the lens when the rule matches. Use `never` to keep it manual. |

Custom lens warnings apply to the active host workspace even when the corresponding metric is hidden or a workload filter is active. Host-level ambient peer health in the host rail, tray, and TUI host switcher uses the host defaults rather than per-lens presentation thresholds, and these visual warnings remain separate from the [planned per-host alerts](https://github.com/mattpjohnston/baro/issues/36). Other pressure and stall signals remain in effect.

## How Auto decides

Auto checks for a frame stream (`frames`), GPU activity or VRAM demand (`compute`), multiple tagged sessions (`sessions`), then storage pressure (`storage`). For each signal it chooses the first visible matching lens. If none match, it uses Default. Gaming, Compute and Development start with the first three rules respectively. Server starts manual. Use `baro lenses edit Server --when storage` to opt in.

In live mode, Auto waits for three consecutive samples to agree before switching, including when returning to Default. Until then it keeps the last confirmed choice in retained history, starting with Default. While an inspector or pinned baseline is open, Auto holds its current lens and shows `Auto suggests <Lens> (held while inspecting)` so the workspace does not reflow mid-read while health readings continue updating live. Host-level ambient peer health in the host rail, tray, and TUI host switcher stays decoupled from both manual and Auto lens thresholds. Scrubbing and `baro history --explain-auto` evaluate the chosen sample directly so a brief spike stays discoverable.

## Where settings live

The GUI, TUI and CLI share `lenses.json`. Set `BARO_LENSES_PATH` to choose an explicit file. Otherwise Baro looks under `$XDG_CONFIG_HOME/baro`, then `%APPDATA%\baro` on Windows or `~/.config/baro` on Unix. An absent file uses the factory setup. If a manual edit leaves invalid settings, Baro reports the error and preserves the file. Correct it or move it aside before restarting.
