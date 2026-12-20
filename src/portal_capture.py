"""Capture one portal-granted PipeWire stream for recording and preview.

The Rust parent consumes fixed-size RGBA preview frames from stdout, sends q on
stdin for EOS, and reads status lines from stderr. No shell is involved.
"""
import argparse
import os
import queue
import shutil
import sys
import threading
import time


def message(text):
    print(text, file=sys.stderr, flush=True)


try:
    import gi
    gi.require_version("Gst", "1.0")
    gi.require_version("GstApp", "1.0")
    from gi.repository import Gio, GLib, Gst, GstApp
except (ImportError, ValueError) as exc:
    message("NEXORA_ERROR:Не удалось загрузить Python GObject/GStreamer: " + str(exc))
    sys.exit(1)


PLUGIN_PACKAGES = {
    "pipewiresrc": "gst-plugin-pipewire", "matroskamux": "gst-plugins-good",
    "mp4mux": "gst-plugins-good", "pulsesrc": "gst-plugins-good", "level": "gst-plugins-good",
    "x264enc": "gst-plugins-ugly", "h264parse": "gst-plugins-bad-libs", "aacparse": "gst-plugins-good",
    "avenc_aac": "gst-libav", "videorate": "gst-plugins-base", "videoscale": "gst-plugins-base",
    "videoconvert": "gst-plugins-base", "audioconvert": "gst-plugins-base",
    "audioresample": "gst-plugins-base", "volume": "gst-plugins-base",
    "audiomixer": "gst-plugins-base", "appsink": "gst-plugins-base",
}


def check_plugins(args):
    required = {"pipewiresrc", "tee", "queue", "capsfilter"}
    if not args.no_preview:
        required.update(("videoscale", "videoconvert", "appsink"))
    if not args.preview_only:
        required.update(("filesink", "videorate", "videoscale", "videoconvert", "x264enc", "h264parse"))
        required.add("mp4mux" if args.mp4 else "matroskamux")
        if args.desktop or args.mic:
            required.update(("pulsesrc", "level", "audioconvert", "audioresample", "audiomixer", "volume", "avenc_aac", "aacparse"))
    missing = sorted(name for name in required if Gst.ElementFactory.find(name) is None)
    if missing:
        packages = sorted({PLUGIN_PACKAGES.get(name, "gstreamer") for name in missing})
        raise RuntimeError("Не найдены или не загрузились компоненты GStreamer: {}. Для Arch/CachyOS проверьте пакеты: {}.".format(", ".join(missing), ", ".join(packages)))


def check_storage(output):
    try:
        free = shutil.disk_usage(os.path.dirname(os.path.abspath(output))).free
    except OSError as exc:
        raise RuntimeError("Не удалось проверить свободное место в папке записи: " + str(exc)) from exc
    if free < 128 * 1024 * 1024:
        raise RuntimeError("В папке записи осталось менее 128 МиБ. Освободите место или выберите другую папку.")
    return free


class Capture:
    def __init__(self, args):
        self.args = args
        self.loop = GLib.MainLoop()
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        self.session = None
        self.request = None
        self.request_subscription = None
        self.session_subscription = None
        self.fd = None
        self.pipeline = None
        self.count = 0
        self.input_count = 0
        self.last_input_count = 0
        self.last_count = 0
        self.next_preview_time = 0.0
        self.record_rate = None
        self.last_time = time.monotonic()
        self.ready = False
        self.stopping = False
        self.result = 1
        self.frames = queue.Queue(maxsize=1)
        self.sequence = 0

    def request_portal(self, method, parameters, on_response):
        self.sequence += 1
        token = "nexora_{}_{}".format(os.getpid(), self.sequence)
        parameters["handle_token"] = GLib.Variant("s", token)
        sender = self.bus.get_unique_name().lstrip(":").replace(".", "_")
        request_path = "/org/freedesktop/portal/desktop/request/{}/{}".format(sender, token)

        def response(_connection, _sender, _path, _interface, _signal, value, *_user_data):
            if self.request_subscription is not None:
                self.bus.signal_unsubscribe(self.request_subscription)
                self.request_subscription = None
            self.request = None
            try:
                code, result = value.unpack()
                if code:
                    self.fail("Портал: запрос {} отклонён или отменён (код {}).".format(method, code))
                    return
                on_response(result)
            except Exception as exc:
                self.fail("Ошибка при обработке ответа портала {}: {}".format(method, exc))

        self.request_subscription = self.bus.signal_subscribe(
            "org.freedesktop.portal.Desktop", "org.freedesktop.portal.Request",
            "Response", request_path, None, Gio.DBusSignalFlags.NONE, response,
        )
        try:
            if method == "CreateSession":
                params = GLib.Variant("(a{sv})", (parameters,))
            elif method == "SelectSources":
                params = GLib.Variant("(oa{sv})", (self.session, parameters))
            else:
                params = GLib.Variant("(osa{sv})", (self.session, "", parameters))
            value = self.bus.call_sync(
                "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
                "org.freedesktop.portal.ScreenCast", method, params,
                GLib.VariantType.new("(o)"), Gio.DBusCallFlags.NONE, 10000, None,
            )
            self.request = value.unpack()[0]
            if self.request != request_path:
                raise RuntimeError("Портал вернул неожиданный идентификатор запроса")
        except Exception:
            if self.request_subscription is not None:
                self.bus.signal_unsubscribe(self.request_subscription)
                self.request_subscription = None
            raise

    def start(self):
        options = {"session_handle_token": GLib.Variant("s", "nexora_session_{}".format(os.getpid()))}
        try:
            self.request_portal("CreateSession", options, self.created)
            threading.Thread(target=self.read_commands, daemon=True).start()
            threading.Thread(target=self.write_frames, daemon=True).start()
            GLib.timeout_add_seconds(1, self.report)
            self.loop.run()
            return self.result
        finally:
            self.cleanup()

    def created(self, result):
        self.session = result["session_handle"]
        self.session_subscription = self.bus.signal_subscribe(
            "org.freedesktop.portal.Desktop", "org.freedesktop.portal.Session", "Closed",
            self.session, None, Gio.DBusSignalFlags.NONE, self.session_closed)
        message("NEXORA_STAGE:Сессия портала создана; выберите экран или окно.")
        options = {"types": GLib.Variant("u", 3), "multiple": GLib.Variant("b", False),
                   "cursor_mode": GLib.Variant("u", 2)}
        message("NEXORA_STAGE:Портал: выбор источника.")
        self.request_portal("SelectSources", options, self.selected)

    def session_closed(self, *_args):
        if not self.stopping:
            self.fail("Системный портал закрыл сеанс захвата. Экран отключён или доступ отозван; проверьте файл записи.")

    def selected(self, _result):
        message("NEXORA_STAGE:Портал: ожидание выбора экрана или окна.")
        self.request_portal("Start", {}, self.granted)

    def granted(self, result):
        streams = result.get("streams", [])
        if len(streams) != 1:
            raise RuntimeError("Портал не предоставил один поток экрана")
        node_id = int(streams[0][0])
        reply, descriptors = self.bus.call_with_unix_fd_list_sync(
            "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.ScreenCast", "OpenPipeWireRemote",
            GLib.Variant("(oa{sv})", (self.session, {})), GLib.VariantType.new("(h)"),
            Gio.DBusCallFlags.NONE, 10000, None, None,
        )
        self.fd = descriptors.get(reply.unpack()[0])
        message("NEXORA_STAGE:Доступ разрешён; подключается поток PipeWire.")
        self.create_pipeline(node_id)

    def create_pipeline(self, node_id):
        Gst.init(None)
        self.pipeline = Gst.Pipeline.new("nexora")

        def element(factory, name=None, **properties):
            item = Gst.ElementFactory.make(factory, name)
            if item is None:
                package = PLUGIN_PACKAGES.get(factory)
                hint = ". Установите пакет {} и перезапустите программу.".format(package) if package else ". Проверьте установку GStreamer."
                raise RuntimeError("Не найден компонент GStreamer: " + factory + hint)
            for name, value in properties.items():
                item.set_property(name.replace("_", "-"), value)
            self.pipeline.add(item)
            return item

        def link(*items):
            for left, right in zip(items, items[1:]):
                if not left.link(right):
                    raise RuntimeError("Не удалось соединить компоненты {} и {}".format(left.get_name(), right.get_name()))

        def capped_queue(buffers):
            return element("queue", max_size_buffers=buffers, max_size_bytes=16 * 1024 * 1024,
                           max_size_time=0, leaky=2)

        src = element("pipewiresrc", path=str(node_id), fd=self.fd, do_timestamp=True)
        src.get_static_pad("src").add_probe(Gst.PadProbeType.BUFFER, self.input_buffer)
        tee = element("tee")
        link(src, tee)
        if not self.args.preview_only:
            mux = element("mp4mux" if self.args.mp4 else "matroskamux")
            sink = element("filesink", location=self.args.output, sync=False)
            link(mux, sink)

            rate = element("videorate", drop_only=True)
            self.record_rate = rate
            caps = "video/x-raw,framerate={}/1".format(self.args.fps)
            if self.args.height:
                caps += ",width={},height={}".format(self.args.height * 16 // 9, self.args.height)
            target = element("capsfilter", caps=Gst.Caps.from_string(caps))
            encoder = element("x264enc", bitrate=self.args.bitrate, key_int_max=self.args.fps * 2)
            if self.args.low_memory:
                # Keep x264 from scaling its worker count with large CPU counts.
                # This can reduce parallelism and therefore FPS; it is opt-in.
                encoder.set_property("threads", 4)
                message("NEXORA_STAGE:Режим экономии памяти: до 4 потоков x264; FPS может снизиться.")
            Gst.util_set_object_arg(encoder, "speed-preset", "ultrafast")
            Gst.util_set_object_arg(encoder, "tune", "zerolatency")
            parser = element("h264parse")
            link(tee, capped_queue(2), element("videoconvert"), element("videoscale", add_borders=True), rate, target, encoder, parser, mux)
            parser.get_static_pad("src").add_probe(Gst.PadProbeType.BUFFER, self.video_buffer)

        if not self.args.no_preview:
            preview_caps = element("capsfilter", caps=Gst.Caps.from_string(
                "video/x-raw,format=RGBA,width=640,height=360"))
            appsink = element("appsink", emit_signals=True, max_buffers=1, drop=True, sync=False)
            appsink.connect("new-sample", self.preview_sample)
            preview_queue = capped_queue(1)
            # Throttle only this branch before scaling. A 10 FPS capsfilter on the
            # tee can influence upstream negotiation and reduce recording FPS.
            preview_queue.get_static_pad("src").add_probe(Gst.PadProbeType.BUFFER, self.preview_throttle)
            link(tee, preview_queue, element("videoscale"), element("videoconvert"), preview_caps, appsink)

        inputs = [("desktop", self.args.desktop, self.args.desktop_volume), ("mic", self.args.mic, self.args.mic_volume)]
        inputs = [(kind, name, volume) for kind, name, volume in inputs if name]
        if inputs and not self.args.preview_only:
            mixer = element("audiomixer")
            for kind, source, volume in inputs:
                audio_caps = element("capsfilter", caps=Gst.Caps.from_string(
                    "audio/x-raw,rate=48000,channels=2"))
                level = element("level", name="nexora-level-" + kind, post_messages=True, interval=100000000)
                link(element("pulsesrc", device=source, do_timestamp=True), capped_queue(8),
                     element("audioconvert"), element("audioresample"), audio_caps,
                     level, element("volume", volume=volume), mixer)
            audio_encoder = element("avenc_aac", bitrate=192000)
            link(mixer, element("audioconvert"), element("audioresample"), audio_encoder,
                 element("aacparse"), mux)

        bus = self.pipeline.get_bus()
        bus.add_signal_watch()
        bus.connect("message", self.bus_message)
        message("NEXORA_STAGE:" + ("Запускается предпросмотр." if self.args.preview_only else "Запускается программный кодировщик H.264 и запись в файл."))
        if self.pipeline.set_state(Gst.State.PLAYING) == Gst.StateChangeReturn.FAILURE:
            raise RuntimeError("Не удалось запустить поток захвата")

    def input_buffer(self, _pad, _info):
        self.input_count += 1
        return Gst.PadProbeReturn.OK

    def preview_throttle(self, _pad, _info):
        now = time.monotonic()
        if now < self.next_preview_time:
            return Gst.PadProbeReturn.DROP
        self.next_preview_time = now + 0.1
        return Gst.PadProbeReturn.OK

    def video_buffer(self, _pad, _info):
        self.count += 1
        if not self.ready:
            self.ready = True
            message("NEXORA_READY")
        return Gst.PadProbeReturn.OK

    def preview_sample(self, sink):
        sample = sink.emit("pull-sample")
        if sample is None:
            return Gst.FlowReturn.OK
        buffer = sample.get_buffer()
        success, data = buffer.map(Gst.MapFlags.READ)
        if success:
            try:
                if len(data.data) == 640 * 360 * 4:
                    frame = bytes(data.data)
                    try:
                        self.frames.put_nowait(frame)
                    except queue.Full:
                        try:
                            self.frames.get_nowait()
                            self.frames.put_nowait(frame)
                        except (queue.Empty, queue.Full):
                            pass
            finally:
                buffer.unmap(data)
        return Gst.FlowReturn.OK

    def write_frames(self):
        while True:
            frame = self.frames.get()
            try:
                sys.stdout.buffer.write(frame)
                sys.stdout.buffer.flush()
            except (BrokenPipeError, OSError):
                return

    def report(self):
        now = time.monotonic()
        elapsed = now - self.last_time
        if elapsed > 0 and self.ready and not self.stopping:
            dropped = self.record_rate.get_property("drop") if self.record_rate is not None else 0
            message("NEXORA_FPS:{:.2f}:{:.2f}:{}".format((self.count - self.last_count) / elapsed,
                (self.input_count - self.last_input_count) / elapsed, dropped))
        self.last_time, self.last_count, self.last_input_count = now, self.count, self.input_count
        return not self.stopping

    def read_commands(self):
        for line in sys.stdin:
            if line.strip() == "q":
                GLib.idle_add(self.stop)
                return
        GLib.idle_add(self.stop)

    def bus_message(self, _bus, event):
        if event.type == Gst.MessageType.ERROR:
            error, details = event.parse_error()
            source = event.src.get_name() if event.src is not None else "неизвестный компонент"
            self.fail("Ошибка GStreamer ({}): {} {}".format(source, error, details or ""))
        elif event.type == Gst.MessageType.ELEMENT:
            structure = event.get_structure()
            if structure is not None and structure.get_name() == "level":
                name = event.src.get_name()
                if name in ("nexora-level-desktop", "nexora-level-mic"):
                    try:
                        peaks = structure.get_value("peak")
                        if peaks:
                            message("NEXORA_LEVEL:{}:{:.2f}".format(name.rsplit("-", 1)[-1], max(peaks)))
                    except (TypeError, ValueError):
                        pass
        elif event.type == Gst.MessageType.EOS:
            if not self.stopping:
                self.fail("Поток записи неожиданно завершился. Проверьте доступ к экрану и воспроизводимость файла.")
            else:
                self.result = 0
                message("NEXORA_STAGE:Поток завершён; контейнер закрывается.")
                self.loop.quit()

    def stop(self):
        if self.stopping:
            return False
        self.stopping = True
        if self.pipeline is not None:
            if not self.pipeline.send_event(Gst.Event.new_eos()):
                self.fail("Не удалось завершить поток записи")
        else:
            self.result = 0
            self.loop.quit()
        return False

    def fail(self, text):
        message("NEXORA_ERROR:" + text)
        self.result = 1
        self.stopping = True
        self.loop.quit()

    def cleanup(self):
        # Cleanup is best-effort and idempotent: a single failed operation must
        # not hide the original capture error or leak the remaining resources.
        if self.pipeline is not None:
            pipeline, self.pipeline = self.pipeline, None
            try:
                pipeline.set_state(Gst.State.NULL)
            except Exception as exc:
                message("Не удалось остановить конвейер GStreamer: " + str(exc))
        for attribute in ("request_subscription", "session_subscription"):
            subscription = getattr(self, attribute)
            setattr(self, attribute, None)
            if subscription is not None:
                try:
                    self.bus.signal_unsubscribe(subscription)
                except Exception as exc:
                    message("Не удалось отменить подписку портала: " + str(exc))
        for attribute, interface in (("request", "org.freedesktop.portal.Request"),
                                     ("session", "org.freedesktop.portal.Session")):
            path = getattr(self, attribute)
            setattr(self, attribute, None)
            if path:
                try:
                    self.bus.call_sync("org.freedesktop.portal.Desktop", path, interface,
                                       "Close", None, None, Gio.DBusCallFlags.NONE, 1000, None)
                except Exception:
                    pass  # Already closed or portal has disappeared.
        if self.fd is not None:
            fd, self.fd = self.fd, None
            try:
                os.close(fd)
            except OSError as exc:
                message("Не удалось закрыть дескриптор PipeWire: " + str(exc))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--output")
    parser.add_argument("--preview-only", action="store_true")
    parser.add_argument("--no-preview", action="store_true")
    parser.add_argument("--low-memory", action="store_true")
    parser.add_argument("--mp4", action="store_true")
    parser.add_argument("--fps", type=int, choices=[30, 60], default=60)
    parser.add_argument("--height", type=int, choices=[0, 720, 1080, 2160], default=0)
    parser.add_argument("--bitrate", type=int, choices=[4000, 8000, 16000], default=8000)
    parser.add_argument("--desktop", default="")
    parser.add_argument("--mic", default="")
    parser.add_argument("--desktop-volume", type=float, default=1.0)
    parser.add_argument("--mic-volume", type=float, default=1.0)
    args = parser.parse_args()
    if not args.preview_only and not args.output:
        parser.error("для записи требуется путь --output")
    if args.preview_only and args.no_preview:
        parser.error("режим предпросмотра нельзя использовать с --no-preview")
    try:
        Gst.init(None)
        check_plugins(args)
        message("NEXORA_STAGE:Необходимые плагины GStreamer найдены.")
        if not args.preview_only:
            free = check_storage(args.output)
            message("NEXORA_STAGE:Папка записи доступна; свободно {:.0f} МиБ.".format(free / 1048576))
        return Capture(args).start()
    except Exception as exc:
        message("NEXORA_ERROR:" + str(exc))
        return 1


if __name__ == "__main__":
    sys.exit(main())
