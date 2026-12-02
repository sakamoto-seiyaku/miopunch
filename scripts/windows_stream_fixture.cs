using System;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Runtime.InteropServices;
using System.Windows;
using System.Windows.Interop;
using System.Windows.Media;

namespace MioCube
{
    // Draws a real, animated window on the sending desktop. It witnesses
    // only experiment-tagged input delivered to this window by Windows.
    public sealed class StreamFixture : FrameworkElement
    {
        private const long ExperimentMarker = 0x4d494f53;
        private static readonly Brush Background = new SolidColorBrush(Color.FromRgb(10, 22, 38));
        private static readonly Brush Teal = new SolidColorBrush(Color.FromRgb(46, 202, 177));
        private static readonly Brush Indigo = new SolidColorBrush(Color.FromRgb(64, 101, 236));
        private static readonly Brush Muted = new SolidColorBrush(Color.FromRgb(176, 195, 216));
        private static readonly Typeface Typeface = new Typeface("Segoe UI");

        private readonly StreamWriter log;
        private readonly Stopwatch clock = Stopwatch.StartNew();
        private TimeSpan? renderTime;
        private long lastReport;
        private int paints;
        private int clicks;
        private int keys;
        private int wheel;
        private bool buttonDown;
        private bool shift;

        private StreamFixture(StreamWriter log) { this.log = log; }

        [DllImport("user32.dll")]
        private static extern IntPtr GetMessageExtraInfo();

        public static void Run(string logPath)
        {
            using (var file = new FileStream(logPath, FileMode.CreateNew, FileAccess.Write, FileShare.Read))
            using (var log = new StreamWriter(file))
            {
                log.AutoFlush = true;
                var scene = new StreamFixture(log);
                var window = new Window {
                    Title = "MioCube stream test",
                    WindowStyle = WindowStyle.None,
                    WindowState = WindowState.Maximized,
                    Content = scene
                };
                window.SourceInitialized += delegate {
                    var source = HwndSource.FromHwnd(new WindowInteropHelper(window).Handle);
                    source.AddHook(scene.ObserveInput);
                };
                window.Loaded += delegate {
                    scene.Emit("ready", ",\"width_dip\":" + (int)scene.ActualWidth
                        + ",\"height_dip\":" + (int)scene.ActualHeight);
                };
                window.PreviewKeyDown += delegate(object sender, System.Windows.Input.KeyEventArgs e) {
                    if (e.Key == System.Windows.Input.Key.Escape
                        && GetMessageExtraInfo().ToInt64() != ExperimentMarker)
                        window.Close();
                };
                CompositionTarget.Rendering += scene.ScheduleFrame;
                try { window.ShowDialog(); }
                finally { CompositionTarget.Rendering -= scene.ScheduleFrame; }
                scene.Emit("closed", ",\"button_down\":" + Bool(scene.buttonDown)
                    + ",\"shift_down\":" + Bool(scene.shift));
            }
        }

        private void ScheduleFrame(object sender, EventArgs e)
        {
            var time = ((RenderingEventArgs)e).RenderingTime;
            if (time == renderTime) return;
            renderTime = time;
            InvalidateVisual();
        }

        protected override void OnRender(DrawingContext dc)
        {
            double width = ActualWidth, height = ActualHeight;
            long now = clock.ElapsedMilliseconds;
            double run = width + 280;
            dc.DrawRectangle(Background, null, new Rect(0, 0, width, height));
            for (int i = 0; i < 6; i++)
            {
                double x = (now * (0.25 + 0.035 * i) + run * i / 6) % run - 140;
                dc.DrawRoundedRectangle(i % 2 == 0 ? Teal : Indigo, null,
                    new Rect(x, height * (0.27 + 0.095 * i), 140, 16), 8, 8);
            }
            Text(dc, "MioCube stream test", 36, 36, 32, Brushes.White);
            Text(dc, now.ToString("0000000", CultureInfo.InvariantCulture) + " ms  •  host clock", 38, 84, 19, Muted);
            Text(dc, "F9 · clicks · scroll   /   Shift and click can be held", 36, height - 79, 21, Brushes.White);
            Text(dc, "Local Esc closes this test window", 37, height - 45, 16, Muted);
            dc.DrawRoundedRectangle(buttonDown ? Indigo : Background, new Pen(Teal, 2),
                new Rect(width / 2 - 150, height / 2 - 34, 300, 68), 12, 12);
            Text(dc, "Click here  ·  " + clicks, width / 2 - 112, height / 2 - 17, 24, Brushes.White);
            Text(dc, "F9 " + keys + "    Scroll " + wheel + "    Shift " + (shift ? "held" : "up"),
                width / 2 - 150, height / 2 + 47, 21, Brushes.White);

            paints++;
            if (now - lastReport >= 1000)
            {
                Emit("source_paint", ",\"frames\":" + paints + ",\"window_ms\":" + (now - lastReport));
                paints = 0;
                lastReport = now;
            }
        }

        private void Text(DrawingContext dc, string text, double x, double y, double size, Brush color)
        {
            var layout = new FormattedText(text, CultureInfo.InvariantCulture, FlowDirection.LeftToRight,
                Typeface, size, color, VisualTreeHelper.GetDpi(this).PixelsPerDip);
            dc.DrawText(layout, new Point(x, y));
        }

        private IntPtr ObserveInput(IntPtr hwnd, int message, IntPtr wp, IntPtr lp, ref bool handled)
        {
            if (GetMessageExtraInfo().ToInt64() != ExperimentMarker) return IntPtr.Zero;
            int code = wp.ToInt32();
            switch (message)
            {
                case 0x100: // WM_KEYDOWN
                case 0x101: // WM_KEYUP
                    bool down = message == 0x100;
                    if (code == 0x78)
                    {
                        if (down) keys++;
                        Emit("f9", ",\"down\":" + Bool(down));
                    }
                    else if (code == 0x10 || code == 0xa0 || code == 0xa1)
                    {
                        shift = down;
                        Emit("shift", ",\"down\":" + Bool(down));
                    }
                    break;
                case 0x201: // WM_LBUTTONDOWN
                    var source = HwndSource.FromHwnd(hwnd);
                    long position = lp.ToInt64();
                    var pixel = new Point((short)position, (short)(position >> 16));
                    Point dip = source.CompositionTarget.TransformFromDevice.Transform(pixel);
                    if (Math.Abs(dip.X - ActualWidth / 2) <= 150
                        && Math.Abs(dip.Y - ActualHeight / 2) <= 34)
                    {
                        buttonDown = true;
                        Emit("left", ",\"down\":true");
                    }
                    break;
                case 0x202: // WM_LBUTTONUP
                    if (buttonDown)
                    {
                        clicks++;
                        buttonDown = false;
                        Emit("left", ",\"down\":false");
                    }
                    break;
                case 0x20a: // WM_MOUSEWHEEL
                    int delta = (short)(code >> 16);
                    wheel += delta;
                    Emit("wheel", ",\"delta\":" + delta);
                    break;
            }
            return IntPtr.Zero;
        }

        private static string Bool(bool value) { return value ? "true" : "false"; }
        private void Emit(string name, string fields)
        {
            log.WriteLine("{\"event\":\"" + name + "\",\"host_ms\":" + clock.ElapsedMilliseconds + fields + "}");
        }
    }
}
