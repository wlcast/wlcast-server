#!/usr/bin/env python3
"""Minimal org.freedesktop.Notifications D-Bus daemon that forwards desktop
notifications (e.g. from WeChat or notify-send) to seam-server over local UDP
127.0.0.1:58189 as `app_name\\tsummary\\tbody` UTF-8 datagrams.
"""
import socket
import sys

import dbus
import dbus.mainloop.glib
import dbus.service
from gi.repository import GLib

UDP_TARGET = ("127.0.0.1", 58189)
BUS_NAME = "org.freedesktop.Notifications"
OBJ_PATH = "/org/freedesktop/Notifications"


class SeamNotifyService(dbus.service.Object):
    def __init__(self, bus):
        super().__init__(bus, OBJ_PATH)
        self._next_id = 1
        self._sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)

    @dbus.service.method(BUS_NAME, out_signature="as")
    def GetCapabilities(self):
        return ["body", "persistence"]

    @dbus.service.method(BUS_NAME, out_signature="ssss")
    def GetServerInformation(self):
        return ("SeamNotifyBridge", "seam", "0.1", "1.2")

    @dbus.service.method(BUS_NAME, in_signature="susssasa{sv}i", out_signature="u")
    def Notify(self, app_name, replaces_id, app_icon, summary, body, actions, hints, expire_timeout):
        nid = int(replaces_id) if int(replaces_id) > 0 else self._next_id
        self._next_id += 1
        clean = lambda s: str(s).replace("\t", " ").replace("\r", " ").replace("\n", " ").strip()
        payload = f"{clean(app_name)}\t{clean(summary)}\t{clean(body)}".encode("utf-8")[:4000]
        try:
            self._sock.sendto(payload, UDP_TARGET)
        except OSError:
            pass
        return dbus.UInt32(nid)

    @dbus.service.method(BUS_NAME, in_signature="u", out_signature="")
    def CloseNotification(self, nid):
        pass


def main():
    dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
    bus = dbus.SessionBus()
    _bus_name = dbus.service.BusName(BUS_NAME, bus)
    _service = SeamNotifyService(bus)
    sys.stderr.write("seam-notify-bridge listening on org.freedesktop.Notifications\n")
    sys.stderr.flush()
    GLib.MainLoop().run()


if __name__ == "__main__":
    main()
