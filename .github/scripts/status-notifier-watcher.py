"""Minimal session-bus tray host for the Linux desktop smoke test."""

import pathlib
import sys

import dbus
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib


INTERFACE = "org.kde.StatusNotifierWatcher"


class Watcher(dbus.service.Object):
    def __init__(self, bus, registered_item):
        self.registered_item = registered_item
        self.name = dbus.service.BusName(INTERFACE, bus)
        super().__init__(self.name, "/StatusNotifierWatcher")

    @dbus.service.method(INTERFACE, in_signature="s")
    def RegisterStatusNotifierItem(self, service):
        self.registered_item.write_text(str(service), encoding="utf-8")

    @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="ss", out_signature="v")
    def Get(self, interface, name):
        if interface == INTERFACE and name == "IsStatusNotifierHostRegistered":
            return dbus.Boolean(True)
        raise dbus.exceptions.DBusException(
            "Unknown property", name="org.freedesktop.DBus.Error.UnknownProperty"
        )


if __name__ == "__main__":
    DBusGMainLoop(set_as_default=True)
    watcher = Watcher(dbus.SessionBus(), pathlib.Path(sys.argv[1]))
    GLib.MainLoop().run()
