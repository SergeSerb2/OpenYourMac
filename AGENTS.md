# Safety rules

The shell may have Accessibility access and can move the user's real windows.

- Never launch the window-managing engine on the user's desktop. That includes
  running the engine without a subcommand, opening the app normally, `make run`,
  and opening `openyourmac://` URLs.
- Allowed engine checks: `--help`, `check-config`, and `send-cmd` to your own
  `launch --ipc-only` listener. Give the listener and its clients a scratch HOME
  and a unique `OYM_MACH_SERVICE=com.openyourmac.engine.<name>test`. Stop it afterward.
- Allowed app checks: `--snapshot <dir>` and `--selftest-config <dir>`, with a
  scratch HOME.
- Never send commands to the installed `com.openyourmac.engine` service.
- A scratch HOME does not isolate windows. Test real windows only in a separate
  macOS account or VM.
