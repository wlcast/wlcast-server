#!/usr/bin/env python3
"""Seam M1 Step 3 seamless desktop workbench (menus, popups, IME, clipboard)."""
import tkinter as tk
from tkinter import font as tkfont

root = tk.Tk()
root.title("Seam · 无缝多窗口测试台 (WeChat-style)")
root.geometry("560x380+120+90")
root.configure(bg="#f5f6f8")

ui_font = ("WenQuanYi Micro Hei", 11)
title_font = ("WenQuanYi Micro Hei", 13, "bold")

# Menubar (creates real X11 override-redirect Menu popups)
menubar = tk.Menu(root, font=ui_font)
file_menu = tk.Menu(menubar, tearoff=0, font=ui_font)
file_menu.add_command(label="新建会话 (New Chat)", command=lambda: log_msg("[菜单] 点击了: 新建会话"))
file_menu.add_command(label="弹出子窗口 (Open Dialog)", command=lambda: open_child_dialog())
file_menu.add_separator()
file_menu.add_command(label="清空日志", command=lambda: clear_log())
menubar.add_cascade(label="文件(File)", menu=file_menu)

edit_menu = tk.Menu(menubar, tearoff=0, font=ui_font)
edit_menu.add_command(label="复制到剪贴板", command=lambda: copy_to_clip())
edit_menu.add_command(label="从剪贴板粘贴", command=lambda: paste_from_clip())
menubar.add_cascade(label="编辑(Edit)", menu=edit_menu)

help_menu = tk.Menu(menubar, tearoff=0, font=ui_font)
help_menu.add_command(label="关于 Seam", command=lambda: log_msg("[菜单] Seam WebRTC Rootless M1 Step 3"))
menubar.add_cascade(label="帮助(Help)", menu=help_menu)
root.config(menu=menubar)

# Header
header = tk.Label(
    root,
    text="Seam M1 Step 3 · 菜单弹窗 / 双向剪贴板 / 中文 IME 直通",
    font=title_font,
    bg="#07c160",
    fg="white",
    pady=10,
)
header.pack(fill=tk.X)

# Message log area
log_box = tk.Text(root, height=9, font=ui_font, bg="white", fg="#1f2328", relief=tk.FLAT, padx=10, pady=8)
log_box.pack(fill=tk.BOTH, expand=True, padx=12, pady=(10, 6))
log_box.insert(tk.END, "欢迎使用 Seam 微信级无缝多窗口测试台！\n")
log_box.insert(tk.END, "• 点击顶部『文件』菜单验证父窗口相对定位 Popup\n")
log_box.insert(tk.END, "• 点击下方按钮验证 Windows ↔ Linux 双向剪贴板同步\n")
log_box.insert(tk.END, "• 在输入框使用本地中文 IME 或按键直接输入\n")


def log_msg(msg: str):
    log_box.insert(tk.END, msg + "\n")
    log_box.see(tk.END)


def clear_log():
    log_box.delete("1.0", tk.END)


def copy_to_clip():
    text = "SEAM_FROM_LINUX_你好世界"
    root.clipboard_clear()
    root.clipboard_append(text)
    root.update()
    log_msg(f"[剪贴板 -> Win] 已写入 Linux CLIPBOARD: {text}")


def paste_from_clip():
    text = None
    for sel_type in ("UTF8_STRING", "STRING"):
        try:
            text = root.clipboard_get(type=sel_type)
            break
        except tk.TclError:
            continue
    if text is None:
        log_msg("[剪贴板] 当前剪贴板为空")
        return
    entry.delete(0, tk.END)
    entry.insert(0, text)
    log_msg(f"[Win -> 剪贴板] 已读取并粘贴: {text}")


def open_child_dialog():
    win = tk.Toplevel(root)
    win.title("Seam · 独立子窗口")
    win.geometry("300x160+420+220")
    win.configure(bg="#ffffff")
    tk.Label(win, text="独立原生子窗口 (Toplevel)", font=title_font, bg="#ffffff", fg="#07c160", pady=16).pack()
    tk.Label(win, text="可独立拖动、聚焦、关闭", font=ui_font, bg="#ffffff", fg="#444").pack()
    tk.Button(win, text="关闭窗口", font=ui_font, command=win.destroy, bg="#e6f7ee").pack(pady=14)
    log_msg("[窗口] 已打开独立子窗口")


# Input bar
bar = tk.Frame(root, bg="#f5f6f8")
bar.pack(fill=tk.X, padx=12, pady=(0, 8))

entry = tk.Entry(bar, font=ui_font, bg="white", fg="#111")
entry.pack(side=tk.LEFT, fill=tk.X, expand=True, ipady=4)
entry.insert(0, "")


def on_send(event=None):
    txt = entry.get().strip()
    if txt:
        log_msg(f"[输入] {txt}")
        entry.delete(0, tk.END)


entry.bind("<Return>", on_send)

tk.Button(bar, text="发送", font=ui_font, bg="#07c160", fg="white", command=on_send, padx=12).pack(side=tk.LEFT, padx=(6, 0))

# Action buttons
btns = tk.Frame(root, bg="#f5f6f8")
btns.pack(fill=tk.X, padx=12, pady=(0, 10))
tk.Button(btns, text="复制到 Linux 剪贴板", font=ui_font, command=copy_to_clip).pack(side=tk.LEFT, padx=(0, 8))
tk.Button(btns, text="从剪贴板粘贴", font=ui_font, command=paste_from_clip).pack(side=tk.LEFT, padx=(0, 8))
tk.Button(btns, text="弹出子窗口", font=ui_font, command=open_child_dialog).pack(side=tk.LEFT)

# Right-click context menu
ctx_menu = tk.Menu(root, tearoff=0, font=ui_font)
ctx_menu.add_command(label="右键菜单 · 复制测试文本", command=copy_to_clip)
ctx_menu.add_command(label="右键菜单 · 粘贴剪贴板", command=paste_from_clip)
ctx_menu.add_command(label="右键菜单 · 弹出子窗口", command=open_child_dialog)


def show_ctx(event):
    try:
        ctx_menu.tk_popup(event.x_root, event.y_root)
    finally:
        ctx_menu.grab_release()


log_box.bind("<Button-3>", show_ctx)

root.mainloop()
