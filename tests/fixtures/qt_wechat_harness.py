#!/usr/bin/env python3
"""Real Qt6 Wayland test harness reproducing WeChat Linux UI patterns for E2E tests.

Covers:
1. Main QMainWindow (640x480) with deterministic widget geometry.
2. QMenu popup ("聊天文件", "设置") launching a second Toplevel QDialog ("微信设置").
3. Qt::Popup EmojiPanel (320x260) with tab switching ("默认表情" -> "自定义表情")
   and sticker selection without premature popup dismissal.
4. QLineEdit receiving zwp_text_input_v3 Chinese/emoji IME commits.
5. Close-to-tray (closeEvent -> hide(), triggering wl_surface.attach(None) unmap)
   and D-Bus StatusNotifierItem Activate -> show()/raise()/activateWindow() remap.
6. D-Bus com.canonical.dbusmenu right-click menu ("打开设置", "显示主窗口").
"""

import json
import os
import sys
import threading
import time

import dbus
import dbus.mainloop.glib
import dbus.service
from gi.repository import GLib
from PyQt6.QtCore import QObject, Qt, pyqtSignal
from PyQt6.QtWidgets import (
    QApplication,
    QDialog,
    QLabel,
    QLineEdit,
    QMainWindow,
    QMenu,
    QPushButton,
    QWidget,
)


class EventLogger:
    def __init__(self, path: str):
        self._path = path
        self._lock = threading.Lock()

    def emit(self, event: str, **kwargs):
        rec = {"event": event, **kwargs}
        line = json.dumps(rec, ensure_ascii=False)
        with self._lock:
            with open(self._path, "a", encoding="utf-8") as f:
                f.write(line + "\n")
                f.flush()


class TrayBridgeSignals(QObject):
    activate_requested = pyqtSignal()
    settings_requested = pyqtSignal()


class HarnessDbusMenu(dbus.service.Object):
    def __init__(self, bus, path: str, signals: TrayBridgeSignals, logger: EventLogger):
        super().__init__(bus, path)
        self._signals = signals
        self._logger = logger

    @dbus.service.method(
        "com.canonical.dbusmenu", in_signature="iias", out_signature="u(ia{sv}av)"
    )
    def GetLayout(self, parent_id, recursion_depth, property_names):
        def make_item(item_id: int, label: str):
            return dbus.Struct(
                (
                    dbus.Int32(item_id),
                    dbus.Dictionary(
                        {
                            "label": dbus.String(label),
                            "enabled": dbus.Boolean(True),
                            "visible": dbus.Boolean(True),
                        },
                        signature="sv",
                    ),
                    dbus.Array([], signature="v"),
                ),
                signature=None,
            )

        root = dbus.Struct(
            (
                dbus.Int32(0),
                dbus.Dictionary({}, signature="sv"),
                dbus.Array(
                    [make_item(101, "打开设置"), make_item(102, "显示主窗口")],
                    signature="v",
                ),
            ),
            signature=None,
        )
        return (dbus.UInt32(1), root)

    @dbus.service.method("com.canonical.dbusmenu", in_signature="isvu", out_signature="")
    def Event(self, item_id, event_id, data, timestamp):
        self._logger.emit("dbusmenu_event", item_id=int(item_id), event_id=str(event_id))
        if int(item_id) == 101 and str(event_id) == "clicked":
            self._signals.settings_requested.emit()
        elif int(item_id) == 102 and str(event_id) == "clicked":
            self._signals.activate_requested.emit()


class HarnessSniItem(dbus.service.Object):
    def __init__(self, bus, path: str, signals: TrayBridgeSignals, logger: EventLogger):
        super().__init__(bus, path)
        self._signals = signals
        self._logger = logger

    @dbus.service.method("org.kde.StatusNotifierItem", in_signature="ii", out_signature="")
    def Activate(self, x, y):
        self._logger.emit("sni_activate", x=int(x), y=int(y))
        self._signals.activate_requested.emit()

    @dbus.service.method(
        "org.freedesktop.DBus.Properties", in_signature="s", out_signature="a{sv}"
    )
    def GetAll(self, iface):
        # 2x2 solid green ARGB pixmap
        px = b"\xff\x07\xc1\x60" * 4
        return dbus.Dictionary(
            {
                "Id": dbus.String("qt-wechat-harness"),
                "Title": dbus.String("Qt WeChat Harness"),
                "ToolTip": dbus.Struct(
                    (
                        dbus.String(""),
                        dbus.Array([], signature="(iiay)"),
                        dbus.String("Qt WeChat Harness"),
                        dbus.String("Running"),
                    ),
                    signature=None,
                ),
                "Menu": dbus.ObjectPath("/MenuBar"),
                "IconPixmap": dbus.Array([(2, 2, dbus.ByteArray(px))], signature="(iiay)"),
            },
            signature="sv",
        )


def start_dbus_sni_thread(signals: TrayBridgeSignals, logger: EventLogger):
    def worker():
        try:
            dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
            bus = dbus.SessionBus()
            _menu = HarnessDbusMenu(bus, "/MenuBar", signals, logger)
            _item = HarnessSniItem(bus, "/StatusNotifierItem", signals, logger)

            # Wait for seam-tray-bridge's StatusNotifierWatcher on the session bus.
            watcher = None
            for _ in range(100):
                try:
                    watcher = bus.get_object(
                        "org.kde.StatusNotifierWatcher", "/StatusNotifierWatcher"
                    )
                    break
                except dbus.DBusException:
                    time.sleep(0.1)

            if watcher is None:
                logger.emit("sni_error", reason="StatusNotifierWatcher not found")
                return

            # Call RegisterStatusNotifierItem asynchronously while pumping GLib.MainLoop
            # so GetAll() and GetLayout() callbacks from seam-tray-bridge do not deadlock.
            iface = dbus.Interface(watcher, "org.kde.StatusNotifierWatcher")
            iface.RegisterStatusNotifierItem(
                "/StatusNotifierItem",
                reply_handler=lambda: logger.emit("sni_registered"),
                error_handler=lambda e: logger.emit("sni_error", reason=str(e)),
            )
            GLib.MainLoop().run()
        except Exception as exc:
            logger.emit("sni_error", reason=repr(exc))

    t = threading.Thread(target=worker, daemon=True)
    t.start()


class SettingsDialog(QDialog):
    def __init__(self, logger: EventLogger):
        super().__init__(None)
        self._logger = logger
        self.setWindowTitle("微信设置")
        self.setFixedSize(360, 240)
        self.setStyleSheet("background-color: #1e6091; color: white;")
        lbl = QLabel("设置界面已打开", self)
        lbl.setGeometry(40, 90, 280, 40)

    def showEvent(self, event):
        super().showEvent(event)
        self._logger.emit("settings_opened")

    def closeEvent(self, event):
        self._logger.emit("settings_closed")
        super().closeEvent(event)


class EmojiPopup(QWidget):
    def __init__(self, parent: QWidget, logger: EventLogger):
        super().__init__(
            parent, Qt.WindowType.Popup | Qt.WindowType.FramelessWindowHint
        )
        self._logger = logger
        self.setFixedSize(320, 260)
        self.setStyleSheet("background-color: #f4f4f4; border: 1px solid #333;")

        self.tab_default = QPushButton("默认表情", self)
        self.tab_default.setGeometry(0, 0, 160, 48)
        self.tab_default.clicked.connect(lambda: self.select_tab("default"))

        self.tab_custom = QPushButton("自定义表情", self)
        self.tab_custom.setGeometry(160, 0, 160, 48)
        self.tab_custom.clicked.connect(lambda: self.select_tab("custom"))

        self.sticker_btn = QPushButton("自定义表情 #1", self)
        self.sticker_btn.setGeometry(40, 80, 240, 120)
        self.sticker_btn.clicked.connect(self.on_sticker_clicked)
        self.current_tab = "default"
        self._update_style()

    def _update_style(self):
        if self.current_tab == "custom":
            self.sticker_btn.setStyleSheet("background-color: #2ecc71; color: black;")
        else:
            self.sticker_btn.setStyleSheet("background-color: #f39c12; color: black;")

    def select_tab(self, tab: str):
        self.current_tab = tab
        self._update_style()
        self._logger.emit("emoji_tab", tab=tab)

    def on_sticker_clicked(self):
        self._logger.emit("sticker_selected", tab=self.current_tab, id="custom_1")
        self.hide()


class MainWindow(QMainWindow):
    def __init__(self, logger: EventLogger, signals: TrayBridgeSignals):
        super().__init__()
        self._logger = logger
        self.setWindowTitle("Qt WeChat Harness")
        self.setFixedSize(640, 480)
        self.setStyleSheet("background-color: #eaeaea;")

        central = QWidget(self)
        self.setCentralWidget(central)

        self.menu_btn = QPushButton("≡ 菜单", central)
        self.menu_btn.setGeometry(20, 10, 120, 40)
        self.menu_btn.clicked.connect(self.open_hamburger_menu)

        self.emoji_btn = QPushButton("☺ 表情", central)
        self.emoji_btn.setGeometry(160, 10, 120, 40)
        self.emoji_btn.clicked.connect(self.open_emoji_popup)

        self.input_box = QLineEdit(central)
        self.input_box.setGeometry(20, 80, 600, 44)
        self.input_box.setPlaceholderText("输入消息...")
        self.input_box.textChanged.connect(
            lambda txt: self._logger.emit("ime_text", text=txt)
        )

        self.settings_dialog = None
        self.emoji_popup = EmojiPopup(self, logger)

        signals.activate_requested.connect(
            self.restore_from_tray, Qt.ConnectionType.QueuedConnection
        )
        signals.settings_requested.connect(
            self.open_settings_from_tray, Qt.ConnectionType.QueuedConnection
        )

    def open_hamburger_menu(self):
        menu = QMenu(self)
        self._active_menu = menu
        menu.setStyleSheet(
            "QMenu { background: #ffffff; border: 1px solid #444; }"
            "QMenu::item { height: 44px; padding: 0px 28px; color: #111; }"
            "QMenu::item:selected { background: #07c160; color: #fff; }"
        )
        act_files = menu.addAction("聊天文件")
        act_files.triggered.connect(lambda: self._logger.emit("menu_files_clicked"))
        act_settings = menu.addAction("设置")
        act_settings.triggered.connect(self.open_settings)
        self._logger.emit("hamburger_menu_opened")
        menu.popup(self.menu_btn.mapToGlobal(self.menu_btn.rect().bottomLeft()))

    def open_emoji_popup(self):
        self.emoji_popup.select_tab("default")
        pos = self.emoji_btn.mapToGlobal(self.emoji_btn.rect().bottomLeft())
        self.emoji_popup.move(pos)
        self.emoji_popup.show()
        self._logger.emit("emoji_popup_opened")

    def open_settings(self):
        if self.settings_dialog is None:
            self.settings_dialog = SettingsDialog(self._logger)
        self.settings_dialog.show()
        self.settings_dialog.raise_()
        self.settings_dialog.activateWindow()

    def open_settings_from_tray(self):
        self._logger.emit("tray_menu_settings")
        self.open_settings()

    def restore_from_tray(self):
        self.show()
        self.raise_()
        self.activateWindow()
        self._logger.emit("tray_restored")

    def closeEvent(self, event):
        # Match WeChat close-to-tray behavior: hide() triggers wl_surface.attach(None) unmap.
        event.ignore()
        self.hide()
        self._logger.emit("closed_to_tray")


def main():
    if len(sys.argv) < 2:
        print("usage: qt_wechat_harness.py <events.jsonl>", file=sys.stderr)
        sys.exit(2)

    logger = EventLogger(sys.argv[1])
    app = QApplication(sys.argv[:1])
    app.setQuitOnLastWindowClosed(False)
    app.setApplicationName("qt-wechat-harness")

    signals = TrayBridgeSignals()
    win = MainWindow(logger, signals)
    win.show()
    logger.emit("started")

    start_dbus_sni_thread(signals, logger)
    sys.exit(app.exec())


if __name__ == "__main__":
    main()
