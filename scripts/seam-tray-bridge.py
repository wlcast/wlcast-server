#!/usr/bin/env python3
"""Minimal org.kde.StatusNotifierWatcher D-Bus bridge for seam-server.

Watches StatusNotifierItem registrations (e.g. Telegram, WeChat, Qt/Electron apps),
converts their IconPixmap (ARGB32 -> <=32x32 RGBA32), and sends compact binary UDP
datagrams to seam-server on 127.0.0.1:58190. Listens on 127.0.0.1:58191 for:
  - `sync`                     -> re-emit all currently registered items
  - `activate\\t<id>\\t<x>\\t<y>` -> call org.kde.StatusNotifierItem.Activate(x, y)
"""
import os
import socket
import struct
import sys

import dbus
import dbus.mainloop.glib
import dbus.service
from gi.repository import GLib

WATCHER_BUS = "org.kde.StatusNotifierWatcher"
WATCHER_PATH = "/StatusNotifierWatcher"
SNI_IFACE = "org.kde.StatusNotifierItem"
DBUSMENU_IFACE = "com.canonical.dbusmenu"
PROPS_IFACE = "org.freedesktop.DBus.Properties"


def _parse_addr(env_name: str, default_host: str, default_port: int):
    raw = os.environ.get(env_name, "").strip()
    if raw and ":" in raw:
        host, port_str = raw.rsplit(":", 1)
        try:
            return (host, int(port_str))
        except ValueError:
            pass
    return (default_host, default_port)


UDP_SERVER = _parse_addr("SEAM_TRAY_SERVER_ADDR", "127.0.0.1", 58190)
UDP_LISTEN = _parse_addr("SEAM_TRAY_LISTEN_ADDR", "127.0.0.1", 58191)


def clean_dbusmenu_label(raw: str) -> str:
    """Unescape dbusmenu mnemonic underscores ('__' -> '_', single '_' stripped)."""
    out = []
    i = 0
    n = len(raw)
    while i < n:
        ch = raw[i]
        if ch == "_":
            if i + 1 < n and raw[i + 1] == "_":
                out.append("_")
                i += 2
                continue
            i += 1
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def parse_dbusmenu_children(children, depth: int = 0, budget=None):
    """Recursively parse com.canonical.dbusmenu layout children into compact dicts."""
    if budget is None:
        budget = [128]
    if depth >= 6 or budget[0] <= 0:
        return []
    out = []
    for raw_child in children or []:
        if budget[0] <= 0:
            break
        try:
            item_id = int(raw_child[0])
            props = raw_child[1]
            sub_children = raw_child[2]
        except Exception:
            continue
        visible = props.get("visible", True)
        if visible is False or visible == 0:
            continue
        is_sep = str(props.get("type", "") or "") == "separator"
        enabled = bool(props.get("enabled", True))
        label = "" if is_sep else clean_dbusmenu_label(str(props.get("label", "") or "")).strip()
        toggle_type = str(props.get("toggle-type", "") or "")
        checked = None
        if toggle_type in ("checkmark", "radio"):
            try:
                tstate = int(props.get("toggle-state", -1))
                if tstate in (0, 1):
                    checked = tstate == 1
            except Exception:
                checked = None
        budget[0] -= 1
        parsed_kids = parse_dbusmenu_children(sub_children, depth + 1, budget)
        if not is_sep and not label and not parsed_kids:
            continue
        out.append(
            {
                "id": item_id,
                "label": label,
                "enabled": enabled,
                "is_separator": is_sep,
                "checked": checked,
                "children": parsed_kids,
            }
        )
    return out


def encode_tray_menu_items(items) -> bytes:
    buf = bytearray()
    buf.extend(struct.pack("!H", len(items)))
    for it in items:
        flags = 0
        if it["enabled"]:
            flags |= 1
        if it["is_separator"]:
            flags |= 2
        if it["checked"] is not None:
            flags |= 4
            if it["checked"]:
                flags |= 8
        label_b = it["label"].encode("utf-8")[:255].decode("utf-8", errors="ignore").encode("utf-8")
        buf.extend(struct.pack("!iBH", int(it["id"]), flags, len(label_b)))
        buf.extend(label_b)
        buf.extend(encode_tray_menu_items(it["children"]))
    return bytes(buf)


def argb_to_rgba_scaled(w: int, h: int, raw: bytes, max_dim: int = 32):
    if w <= 0 or h <= 0 or len(raw) < w * h * 4:
        return 0, 0, b""
    if w <= max_dim and h <= max_dim:
        tw, th = w, h
    else:
        scale = min(max_dim / float(w), max_dim / float(h))
        tw = max(1, int(round(w * scale)))
        th = max(1, int(round(h * scale)))

    out = bytearray(tw * th * 4)
    dst = 0
    for y in range(th):
        sy = min(h - 1, (y * h) // th)
        row_off = sy * w * 4
        for x in range(tw):
            sx = min(w - 1, (x * w) // tw)
            src = row_off + sx * 4
            a = raw[src]
            r = raw[src + 1]
            g = raw[src + 2]
            b = raw[src + 3]
            out[dst] = r
            out[dst + 1] = g
            out[dst + 2] = b
            out[dst + 3] = a
            dst += 4
    return tw, th, bytes(out)


def default_tray_icon_rgba():
    w = h = 16
    out = bytearray(w * h * 4)
    cx = cy = 7.5
    for y in range(h):
        for x in range(w):
            d2 = (x - cx) ** 2 + (y - cy) ** 2
            off = (y * w + x) * 4
            if d2 <= 49.0:
                out[off : off + 4] = bytes([0x29, 0xA8, 0xEA, 0xFF])
    return w, h, bytes(out)


class SeamTrayWatcher(dbus.service.Object):
    def __init__(self, bus):
        super().__init__(bus, WATCHER_PATH)
        self._bus = bus
        self._items = {}  # key -> (bus_name, obj_path)
        self._menu_paths = {}  # key -> (bus_name, menu_path)
        self._watched_menus = set()  # set of (bus_name, menu_path)
        self._peers = [UDP_SERVER]  # active seam-server session UDP endpoints
        self._sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self._cmd_sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self._cmd_sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._cmd_sock.bind(UDP_LISTEN)
        self._cmd_sock.setblocking(False)
        GLib.io_add_watch(self._cmd_sock.fileno(), GLib.IO_IN, self._on_udp_cmd)

        bus.add_signal_receiver(
            self._on_name_owner_changed,
            signal_name="NameOwnerChanged",
            dbus_interface="org.freedesktop.DBus",
        )

    @dbus.service.method(WATCHER_BUS, in_signature="s", sender_keyword="sender")
    def RegisterStatusNotifierItem(self, service, sender=None):
        service = str(service)
        if service.startswith("/"):
            bus_name = str(sender)
            obj_path = service
        else:
            bus_name = service
            obj_path = "/StatusNotifierItem"
        key = f"{bus_name}{obj_path}"
        if key not in self._items:
            self._items[key] = (bus_name, obj_path)
            self._watch_item_signals(key, bus_name, obj_path)
            self.StatusNotifierItemRegistered(key)
        self._push_item(key)

    @dbus.service.method(WATCHER_BUS, in_signature="s")
    def RegisterStatusNotifierHost(self, _service):
        pass

    @dbus.service.method(
        "org.freedesktop.DBus.Introspectable",
        in_signature="",
        out_signature="s",
        path_keyword="object_path",
        connection_keyword="connection",
    )
    def Introspect(self, object_path, connection):
        xml = super().Introspect(object_path, connection)
        props_xml = (
            '    <property name="RegisteredStatusNotifierItems" type="as" access="read"/>\n'
            '    <property name="IsStatusNotifierHostRegistered" type="b" access="read"/>\n'
            '    <property name="ProtocolVersion" type="i" access="read"/>\n'
        )
        marker = f'<interface name="{WATCHER_BUS}">'
        if marker in xml and "IsStatusNotifierHostRegistered" not in xml:
            xml = xml.replace(marker, f"{marker}\n{props_xml}", 1)
        return xml

    @dbus.service.method(PROPS_IFACE, in_signature="ss", out_signature="v")
    def Get(self, iface, prop):
        if prop == "RegisteredStatusNotifierItems":
            return dbus.Array(list(self._items.keys()), signature="s")
        if prop == "IsStatusNotifierHostRegistered":
            return dbus.Boolean(True)
        if prop == "ProtocolVersion":
            return dbus.Int32(0)
        return dbus.String("")

    @dbus.service.method(PROPS_IFACE, in_signature="s", out_signature="a{sv}")
    def GetAll(self, iface):
        return {
            "RegisteredStatusNotifierItems": dbus.Array(list(self._items.keys()), signature="s"),
            "IsStatusNotifierHostRegistered": dbus.Boolean(True),
            "ProtocolVersion": dbus.Int32(0),
        }

    @dbus.service.signal(WATCHER_BUS, signature="s")
    def StatusNotifierItemRegistered(self, service):
        pass

    @dbus.service.signal(WATCHER_BUS, signature="s")
    def StatusNotifierItemUnregistered(self, service):
        pass

    @dbus.service.signal(WATCHER_BUS)
    def StatusNotifierHostRegistered(self):
        pass

    def _watch_item_signals(self, key, bus_name, obj_path):
        for sig in ("NewIcon", "NewTitle", "NewToolTip", "NewAttentionIcon", "NewStatus"):
            self._bus.add_signal_receiver(
                lambda *_a, k=key: self._push_item(k),
                signal_name=sig,
                dbus_interface=SNI_IFACE,
                bus_name=bus_name,
                path=obj_path,
            )

    def _on_name_owner_changed(self, name, _old_owner, new_owner):
        if new_owner:
            return
        name = str(name)
        gone = [k for k, (bn, _) in self._items.items() if bn == name]
        for k in gone:
            del self._items[k]
            mp = self._menu_paths.pop(k, None)
            if mp is not None:
                self._watched_menus.discard(mp)
            self.StatusNotifierItemUnregistered(k)
            self._send_remove(k)

    def _push_item(self, key):
        entry = self._items.get(key)
        if not entry:
            return
        bus_name, obj_path = entry
        try:
            proxy = self._bus.get_object(bus_name, obj_path)
            props = dbus.Interface(proxy, PROPS_IFACE)
            all_props = props.GetAll(SNI_IFACE)
        except Exception as e:
            sys.stderr.write(f"seam-tray-bridge: read {key} failed: {e}\n")
            sys.stderr.flush()
            return

        title = str(all_props.get("Title", "") or all_props.get("Id", "") or "Seam App")
        tooltip = title
        tt = all_props.get("ToolTip")
        if tt and len(tt) >= 3:
            t_title = str(tt[2] or "").strip()
            t_desc = str(tt[3] or "").strip() if len(tt) >= 4 else ""
            combined = " - ".join(p for p in (t_title, t_desc) if p)
            if combined:
                tooltip = combined

        w, h, rgba = 0, 0, b""
        pixmaps = all_props.get("IconPixmap") or []
        best = None
        for pm in pixmaps:
            try:
                pw, ph, pdata = int(pm[0]), int(pm[1]), bytes(pm[2])
                if pw > 0 and ph > 0 and len(pdata) >= pw * ph * 4:
                    score = abs(max(pw, ph) - 32)
                    if best is None or score < best[0]:
                        best = (score, pw, ph, pdata)
            except Exception:
                continue
        if best is not None:
            w, h, rgba = argb_to_rgba_scaled(best[1], best[2], best[3], 32)
        if w == 0 or h == 0:
            w, h, rgba = default_tray_icon_rgba()

        id_b = key.encode("utf-8")[:255].decode("utf-8", errors="ignore").encode("utf-8")
        title_b = title.encode("utf-8")[:255].decode("utf-8", errors="ignore").encode("utf-8")
        tip_b = tooltip.encode("utf-8")[:512].decode("utf-8", errors="ignore").encode("utf-8")
        pkt = (
            struct.pack("!BHHHHH", 1, len(id_b), len(title_b), len(tip_b), w, h)
            + id_b
            + title_b
            + tip_b
            + rgba
        )
        for peer in list(self._peers):
            try:
                self._sock.sendto(pkt, peer)
            except OSError:
                pass

        menu_path = str(all_props.get("Menu", "") or "").strip()
        if menu_path.startswith("/") and menu_path != "/":
            mp = (bus_name, menu_path)
            self._menu_paths[key] = mp
            if mp not in self._watched_menus:
                self._watched_menus.add(mp)
                for sig in ("LayoutUpdated", "ItemsPropertiesUpdated"):
                    self._bus.add_signal_receiver(
                        lambda *_a, k=key: self._push_menu(k, call_about_to_show=False),
                        signal_name=sig,
                        dbus_interface=DBUSMENU_IFACE,
                        bus_name=bus_name,
                        path=menu_path,
                    )
            self._push_menu(key)

    def _push_menu(self, key, call_about_to_show: bool = True):
        mp = self._menu_paths.get(key)
        if not mp:
            return
        bus_name, menu_path = mp
        try:
            proxy = self._bus.get_object(bus_name, menu_path)
            menu_iface = dbus.Interface(proxy, DBUSMENU_IFACE)
            if call_about_to_show:
                try:
                    menu_iface.AboutToShow(dbus.Int32(0))
                except Exception:
                    pass
            _rev, layout = menu_iface.GetLayout(
                dbus.Int32(0),
                dbus.Int32(-1),
                dbus.Array(
                    [
                        "label",
                        "enabled",
                        "visible",
                        "type",
                        "toggle-type",
                        "toggle-state",
                        "children-display",
                    ],
                    signature="s",
                ),
            )
            items = parse_dbusmenu_children(layout[2])
        except Exception as e:
            sys.stderr.write(f"seam-tray-bridge: GetLayout({key}) failed: {e}\n")
            sys.stderr.flush()
            return

        id_b = key.encode("utf-8")[:255].decode("utf-8", errors="ignore").encode("utf-8")
        pkt = struct.pack("!BH", 3, len(id_b)) + id_b + encode_tray_menu_items(items)
        if len(pkt) > 32000:
            return
        for peer in list(self._peers):
            try:
                self._sock.sendto(pkt, peer)
            except OSError:
                pass

    def _send_remove(self, key):
        id_b = key.encode("utf-8")[:255].decode("utf-8", errors="ignore").encode("utf-8")
        pkt = struct.pack("!BH", 2, len(id_b)) + id_b
        for peer in list(self._peers):
            try:
                self._sock.sendto(pkt, peer)
            except OSError:
                pass

    def _on_udp_cmd(self, _fd, _cond):
        try:
            data, addr = self._cmd_sock.recvfrom(4096)
        except OSError:
            return True
        text = data.decode("utf-8", errors="ignore").strip()
        if text == "sync":
            if addr not in self._peers:
                self._peers.append(addr)
                if len(self._peers) > 8:
                    self._peers = self._peers[-8:]
            for k in list(self._items.keys()):
                self._push_item(k)
        elif text.startswith("activate\t"):
            parts = text.split("\t")
            if len(parts) >= 4:
                key = parts[1]
                x = int(parts[2])
                y = int(parts[3])
                entry = self._items.get(key)
                if entry:
                    bus_name, obj_path = entry
                    try:
                        proxy = self._bus.get_object(bus_name, obj_path)
                        iface = dbus.Interface(proxy, SNI_IFACE)
                        iface.Activate(dbus.Int32(x), dbus.Int32(y))
                    except Exception as e:
                        sys.stderr.write(f"seam-tray-bridge: Activate({key}) failed: {e}\n")
                        sys.stderr.flush()
        elif text.startswith("menu_click\t"):
            parts = text.split("\t")
            if len(parts) >= 3:
                key = parts[1]
                try:
                    item_id = int(parts[2])
                except ValueError:
                    return True
                mp = self._menu_paths.get(key)
                if mp:
                    bus_name, menu_path = mp
                    try:
                        proxy = self._bus.get_object(bus_name, menu_path)
                        menu_iface = dbus.Interface(proxy, DBUSMENU_IFACE)
                        menu_iface.Event(
                            dbus.Int32(item_id),
                            dbus.String("clicked"),
                            dbus.Int32(0),
                            dbus.UInt32(0),
                        )
                    except Exception as e:
                        sys.stderr.write(
                            f"seam-tray-bridge: Event({key}, {item_id}) failed: {e}\n"
                        )
                        sys.stderr.flush()
        return True


def main():
    dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
    bus = dbus.SessionBus()
    _bus_name = dbus.service.BusName(WATCHER_BUS, bus)
    _watcher = SeamTrayWatcher(bus)
    sys.stderr.write("seam-tray-bridge listening on org.kde.StatusNotifierWatcher\n")
    sys.stderr.flush()
    GLib.MainLoop().run()


if __name__ == "__main__":
    main()
