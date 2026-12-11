---
description: "Known plugin problems and their fixes: the listener gate, sandbox limits, theme keys, compiled backends, global names, test side effects, tour targets"
metadata:
  order: 4
  label: "Plugins: known problems"
  default_enabled: false
  load_condition: "Before calling a plugin done, or when a plugin tool, panel, node, theme, tour or sound doesn't behave"
---

# Plugin known problems

Check these before you tell the user a plugin works.

## Backend

| Problem | Do this |
|---|---|
| A tool marked `listener=True` is refused with "UEFN listener offline" whenever the UEFN editor is closed. | Mark only tools that call `api.listener` or a UEFN tool; the default (`listener=False`) always runs. |
| A panel RPC written as `lambda params=None: …` fails: the host calls RPCs with the panel's params as **keyword arguments** (`fn(**params)`). | Name the parameters: `api.register_panel_rpc("list", lambda kind="": list_items(kind))`. |
| A tool or node that raises on empty input fails `ducky_plugin_test`. | Return `{"ok": False, "error": "…"}` for missing or bad input. |
| `ducky_plugin_test` calls every tool and node with empty input, and its throwaway copy covers only the plugin's own data: a default that switches the theme, fires a hook, writes project files or calls UEFN really does it. | No acting defaults (`theme: str = ""`), or list the tool in `agent.tools.destructive_tools`. |
| Tool names, listener command names, hook ids and Verse template ids are global: a name another plugin already uses is refused or collides. | Prefix every one with the plugin id (`card_shop_list`, `card_shop.sold`); hyphens become underscores in Python names. |
| `from backend import x` / `import backend.x` loads the **app's** package. | Import your own modules relatively: `from . import x`. |
| Reading your own `.py` (`__file__`, `inspect.getsource`) or loading `.py` by path breaks once the plugin is published (compiled). Validate rejects it. | Keep data in `.json` / `.txt` beside the module or in `assets/`; import modules. One long module cut into files: mark the list of files `# ducky-build: one module` (plugin_publishing, What compiles). |
| `importlib.reload()` of your own modules raises `SystemError` in the compiled build, so whatever calls it (often a save) breaks. Validate rejects it. | Reload only when running from source (skip it when `'__compiled__' in globals()`), or don't reload. |
| A watcher, timer or session that `register()` started kept Ducky's plugin host, and every plugin loaded in it, in memory all day: a running plugin thread counts as busy, so the host is never restarted (Dec 2026: two plugins held a 572 MB host for 15 hours). | Start background work on first use or while the program it watches runs, end it when idle, and stop it in `unload()` (`ai_plugins`, Background work and memory). Validate warns. |
| After a disable or an update, the old copy's threads kept running beside the new one. | Give the backend a module-level `unload()` that stops every thread, timer, subprocess and connection it started. Validate warns when a backend makes threads and has none. |
| Logs, tool errors and node results end up in Settings → Errors and in Support feedback. `api.log` scrubs folders, emails and keys, but not what you put in a result. | Never put the user's chat text, keys or files in logs or errors; secrets go in `secret_keys`. |
| `scripts/`, `deploy/`, `tests/`, `test_*.py`, `*.zip`, `*.bin` never ship. | Keep runtime files elsewhere. |
| Works on Windows, won't load on Linux: `import winreg` / `ctypes.windll` at module level, `os.environ["LOCALAPPDATA"]`, `.exe` names, `os.startfile`, case-mismatched file names. | Guard Windows code with `sys.platform == "win32"` and use `api.local_dir()` / `shutil.which` (`plugin_platforms` has the full list). |
| The Store card says **Windows only**, or a Linux install says "This plugin has no Linux build yet". | No build for that platform: `ducky_plugin_publish` builds for this PC only. Release all three (`plugin_platforms` § Release). |
| A listener handler that saves assets in a loop (`EditorAssetLibrary.save_loaded_asset` / `save_asset` per asset) froze UEFN and grew it past 80 GB: with UEFN revision control each save runs the checkout prompt, every failed checkout opens a modal "Unable to Check Out From Revision Control!" dialog with its own swap chain, and each waits ~14 s. The log shows it as `Swap chain created` after every `InternalPromptForCheckoutAndSave`. | Create or edit everything first, then save once: `unreal.EditorLoadingAndSavingUtils.save_packages([a.get_outermost() for a in assets], True)` (at most one dialog). Same for PCG output: a graph instance set to Generate On Load rebuilds on every open and save; spawn volumes with Generate On Demand. |
| A listener handler that changed the materials of many existing StaticMeshes (`set_material` in a loop) froze UEFN for hours and took tens of GB: every change rebuilds the whole mesh (~1.5 min each, `LogStaticMesh: Waiting for static meshes to be ready`), all inside one editor frame. | Don't edit existing meshes in bulk. For PCG / ISM use material overrides on the spawner (`templateDescriptor.descriptor.overrideMaterials`) or per component; set materials only on meshes you are creating. |
| `api.data.put` over 1 MB raises. | One doc per record; big blobs go in `put_file`. |
| A panel RPC or tool returning more than 1 MB (a whole road network, a mesh, a big list) failed in the desktop window with "message over 1048576 bytes". | Fixed in the app: a big reply is parked and the page fetches it over HTTP. Still keep replies lean (round numbers, short keys, page lists): every MB is parsed on the window thread. |
| Validate warned "writes files of its own" for a cache in `api.local_dir()`. | Writes whose function calls `api.local_dir()` (itself or through a helper that returns a path under it) are this PC's cache and pass. Anything a teammate needs goes in `api.data` or a `team_folders` folder. |
| Adding `team_folders` to a plugin whose data is already on a team copy leaves the team copy without those files: switching the plugin to the team then asks for a first share ("Copy Local into the team" in the plugin's bar), and the plugin can sit on Local until then. | Only declare a team folder for files an outside program must read. A file you can rebuild from `api.data` (a heightmap from a stored grid) goes in `api.local_dir()` and is rebuilt on demand. |
| Teammates on the same team copy don't see the data: the plugin wrote it to a file or folder of its own, or inside the island folder (UEFN revision control carries that, so the host never shares it). Validate warns. | Records in `api.data`; real files in a `team_folders` folder under `{LOCALAPPDATA}/UEFN-Ducky/<id>/` (`plugin_data`). |
| No `"data_sharing"` in `plugin.json`: validate warns and every Store build refuses the plugin. | Ask the user whether their team shares its data, then set `true` or `false` (`ai_plugins` rule 8). |
| The Store rejected a release: "plugin needs an icon". That version number is used up. | `ducky_plugin_set_icon` (ask first, `ai_plugins` rule 14), raise `version`, publish again. |
| One big doc (`db.json`) for everything: two teammates editing different records lock and conflict on the whole thing. | One named doc per record (`card.pip` with a `name`). |
| Writes raise `PermissionError` when the shared copy is read-only or access was lost. | Catch it in tools and return the message as `{"ok": False, "error": …}`. |
| `api.data.delete(key)` doesn't remove a `sensitive=True` doc while the plugin uses a shared space. | `api.data.personal().delete(key)`. |
| `api.call_tool` raises `ValueError` when the tool fails; a destructive tool it calls still waits for the user's Allow. | Catch and report; don't call destructive tools from nodes that run unattended. |
| Push events reach every panel subscribed to that type. | Prefix event types with your plugin id (`card_shop_changed`). |
| Workflow nodes pass on only the returned keys that match an output pin id. | Return `{"ok": True, "<pin id>": value, …}` for every declared output. |
| A secret read with `get_key` is empty until the user saves it. | Return a clear error naming the Settings tab; register `api.register_secret_test`. |
| Settings `select` options are `{value, label}`, workflow `config_fields` options `{id, label}`; a settings `default` is only what Settings shows until the user changes it. | Use the right shape for each; give every settings read the same fallback. |

## Panels

| Problem | Do this |
|---|---|
| Theme keys from `theme.get` / `appearance_theme` come **without** `--`; code that checks `key.startsWith("--")` never applies anything. | Link the UI kit, or `setProperty("--" + key, value)`. |
| `var(--font-family)`, `var(--primary)`, `var(--text-color)` don't exist: validate rejects them. | `var(--font-ui)`, `var(--accent)`, `var(--fg)`; the full list is in `plugin_look`. |
| The kit tag with an absolute path or the wrong depth leaves the panel unstyled. | `../../_kit/ducky.js` from `ui/<page>.html`, one more `../` per folder. |
| The iframe is sandboxed without same-origin or modals: `alert`, `confirm`, `prompt`, `localStorage`, cookies and `window.top` navigation fail; POSTs to `/__panel_*` are rejected. | Show messages in the page (`dk-error`, a confirm row); keep state with `prefs.*` / `data.*`; talk to the host with the bridge. |
| Hidden tabs keep running (timers, polling, video) and `document.visibilityState` stays `visible`. | Pause on `panel.visibility` with `visible: false`. |
| Moving a tab to a floating window reloads the page. | Restore from `prefs` / `data` on load. |
| Scope switches and syncs change the data under an open panel. | On `plugin_scope_changed` with `reason: "synced"`, re-read the `keys` it lists and keep the open item; start over only on `"switched"`. |
| Loading your own scripts with `fetch` + `eval`. | `<script src>` / `<link href>` for your files. |
| Anything from the internet (CDN scripts like unpkg or Tailwind's, outside stylesheets or fonts, `import` from a URL) is blocked, so the panel loads broken or unstyled. Validate rejects it. | `ducky_plugin_vendor` the exact npm version into `ui/vendor/` and load it from there; for styling use the UI kit and Appearance variables. |
| `prefs.set` keeps only booleans, strings, numbers and `null`. | Store objects with `data.put`. |
| Native `<select>`, range sliders, checkboxes and radios look like the OS, not Ducky. Validate warns. | `DuckyKit.dropdown` / `slider` / `toggle` / `chip` / `segmented` / `choices` from the kit (`plugin_look` § Custom controls). |
| A canvas or WebGL view with a light-on-dark assumption: lights or materials coloured from `var(--fg)` go dark in a light theme. | Colour the data from Appearance variables, but light the scene with plain white (`0xffffff`) and tint it; read the variables again on `appearance_theme`. |

## App surfaces

| Problem | Do this |
|---|---|
| Tour and Show me steps only resolve **registered** target ids. | Use ids from `ducky_ui_list_targets`; a plugin header button is `header.button.<plugin id>.<button id>` (`header.button.<button id>` in its own walkthrough), its Settings tab `settings.tab.<tab id>`. |
| On a narrow window the header buttons fold into a menu, so a step on a plugin header button can't show until that menu is open. | Start the tour on `shell.header` (the top bar) and name the button. |
| `api.set_appearance_profile` switches only to the plugin's **own** `appearance.profiles`, and replaces whatever the user had picked. | Tell the user you switched it and that Settings → Appearance switches back. |
| `api.emit_hook` fires only hooks the plugin declares, and plays nothing until the user puts a sound on that hook. | Declare the hook in `contributes.hooks`; show the user Settings → Appearance → Sounds. |
| `listener/` handlers load only for enabled plugins and only in a running UEFN. | Enable the plugin with UEFN open (Ducky reloads the listener), then call `api.listener`. |
| A Text to Image backend tool must take `wait` and `output_dir` (and `confirm_spend` when paid) and return `downloaded: [paths]`. | Follow `plugin_examples_app` § Image generators. |
| The first `ducky_plugin_test` of a new AI plugin stops with `needs_trust`. | Stop and let the user confirm once; then test again. |
| `ducky_plugin_test` skips the panel checks when the app window isn't open. | Ask the user to open Ducky, test again. |
| Store installs don't update when `version` stays the same. | Raise `version` before every publish. |
| A compiled build needs UEFN Ducky 1.2.357 or newer; the Store hides it from older apps. | The build sets `min_app_version` to at least 1.2.357; never lower it by hand. |
| A compiled build made outside the build engine (Nuitka or zig run by hand) uses the build PC's CPU features, so on other PCs Ducky dies with illegal instruction `0xC000001D` while loading it. | Build only with the build engine (it compiles and links for baseline x86-64). Before publishing: `objdump -d <file>.pyd \| grep -cE '%(y\|z)mm'` must print `0`. |
