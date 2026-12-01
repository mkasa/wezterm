---
tags:
  - keys
  - clipboard
---
# `treat_synthesized_ctrl_v_as_paste = false`

{{since('nightly')}}

Programs that insert text on your behalf, such as dictation tools, commonly
do so by placing the text on the clipboard and then synthesizing a *Ctrl-V*
keypress.  In a terminal *Ctrl-V* is passed through to the running program
rather than pasting, so the text doesn't arrive and a literal `^V` may be
shown instead.

When this option is set to `true`, a *Ctrl-V* keypress that was synthesized
by another program is presented as the `Paste` key, which is assigned to
[PasteFrom 'Clipboard'](../keyassignment/PasteFrom.md) by default.  A
*Ctrl-V* that is typed on a physical keyboard is not affected.

It isn't possible to tell which program synthesized a keypress, so this
applies to every program that does so, including key remapping and
automation tools.

This option only has an effect on Windows.

```lua
config.treat_synthesized_ctrl_v_as_paste = true
```
