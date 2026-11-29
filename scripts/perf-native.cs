using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Globalization;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

namespace DeskCrateBench {
    public static class Win32 {
        [StructLayout(LayoutKind.Sequential)]
        public struct Rect {
            public int Left, Top, Right, Bottom;
            public int Width { get { return Right - Left; } }
            public int Height { get { return Bottom - Top; } }
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct ScreenPoint {
            public readonly int X, Y;
            public ScreenPoint(int x, int y) { X = x; Y = y; }
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct MouseInput {
            public int X, Y;
            public uint Data, Flags, Time;
            public UIntPtr ExtraInfo;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct Input {
            public uint Type;
            public MouseInput Mouse;
        }

        private delegate bool VisitWindow(IntPtr window, IntPtr state);

        [DllImport("user32.dll")]
        private static extern bool EnumWindows(VisitWindow callback, IntPtr state);
        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern IntPtr FindWindowW(string windowClass, string title);
        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern int GetClassNameW(IntPtr window, StringBuilder name, int capacity);
        [DllImport("user32.dll")]
        private static extern uint GetWindowThreadProcessId(IntPtr window, out uint process);
        [DllImport("user32.dll")]
        private static extern bool IsWindowVisible(IntPtr window);
        [DllImport("user32.dll")]
        private static extern bool GetWindowRect(IntPtr window, out Rect rect);
        [DllImport("user32.dll")]
        private static extern IntPtr WindowFromPoint(ScreenPoint point);
        [DllImport("user32.dll", SetLastError = true)]
        private static extern bool GetCursorPos(out ScreenPoint point);
        [DllImport("user32.dll", SetLastError = true)]
        private static extern bool SetCursorPos(int x, int y);
        [DllImport("user32.dll")]
        private static extern short GetAsyncKeyState(int key);
        [DllImport("user32.dll", SetLastError = true)]
        private static extern uint SendInput(uint count, Input[] input, int size);
        [DllImport("user32.dll")]
        public static extern uint GetDpiForSystem();
        [DllImport("user32.dll")]
        public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
        [DllImport("user32.dll", SetLastError = true)]
        private static extern bool SystemParametersInfoW(uint action, uint value, out Rect rect, uint flags);
        [DllImport("user32.dll", SetLastError = true)]
        private static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int w, int h, uint flags);
        [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern IntPtr CreateWindowExW(uint exStyle, string windowClass, string title, uint style,
            int x, int y, int width, int height, IntPtr parent, IntPtr menu, IntPtr instance, IntPtr data);
        [DllImport("user32.dll")]
        private static extern bool ShowWindow(IntPtr window, int command);
        [DllImport("user32.dll")]
        private static extern bool UpdateWindow(IntPtr window);
        [DllImport("user32.dll", SetLastError = true)]
        private static extern bool DestroyWindow(IntPtr window);
        [DllImport("user32.dll", SetLastError = true)]
        private static extern bool PostMessageW(IntPtr window, uint msg, IntPtr wParam, IntPtr lParam);
        [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern uint RegisterWindowMessageW(string name);
        [DllImport("user32.dll")]
        public static extern uint GetGuiResources(IntPtr process, uint flags);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool QueryProcessCycleTime(IntPtr process, out ulong cycles);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool K32GetProcessMemoryInfo(IntPtr process, ref ProcessMemoryCounters counters, uint size);

        [StructLayout(LayoutKind.Sequential)]
        public struct ProcessMemoryCounters {
            public uint Size, PageFaultCount;
            public UIntPtr PeakWorkingSetSize, WorkingSetSize;
            public UIntPtr QuotaPeakPagedPoolUsage, QuotaPagedPoolUsage;
            public UIntPtr QuotaPeakNonPagedPoolUsage, QuotaNonPagedPoolUsage;
            public UIntPtr PagefileUsage, PeakPagefileUsage, PrivateUsage;
        }

        public static bool HasDeskCrateHost() {
            return FindWindowW("DeskCrateHost", null) != IntPtr.Zero;
        }

        public static ProcessMemoryCounters Memory(IntPtr process) {
            uint size = (uint)Marshal.SizeOf(typeof(ProcessMemoryCounters));
            var counters = new ProcessMemoryCounters { Size = size };
            if (!K32GetProcessMemoryInfo(process, ref counters, size)) throw new Win32Exception();
            return counters;
        }

        public static ulong Cycles(IntPtr process) {
            ulong cycles;
            if (!QueryProcessCycleTime(process, out cycles)) throw new Win32Exception();
            return cycles;
        }

        public static IntPtr[] Windows(int pid, string windowClass, bool visible) {
            var matches = new List<IntPtr>();
            var name = new StringBuilder(64);
            EnumWindows(delegate(IntPtr window, IntPtr state) {
                uint owner;
                GetWindowThreadProcessId(window, out owner);
                if (owner == pid && (!visible || IsWindowVisible(window))) {
                    GetClassNameW(window, name, name.Capacity);
                    if (name.ToString() == windowClass) matches.Add(window);
                }
                return true;
            }, IntPtr.Zero);
            return matches.ToArray();
        }

        public static Rect Bounds(IntPtr window) {
            Rect rect;
            if (!GetWindowRect(window, out rect)) throw new InvalidOperationException("Window disappeared.");
            return rect;
        }

        public static Rect WorkArea() {
            Rect rect;
            if (!SystemParametersInfoW(0x0030, 0, out rect, 0)) throw new Win32Exception();
            return rect;
        }

        public static bool IsExposed(IntPtr window, int left, int top, int width, int height) {
            int right = left + width - 1;
            int bottom = top + height - 1;
            return WindowFromPoint(new ScreenPoint(left, top)) == window &&
                WindowFromPoint(new ScreenPoint(right, top)) == window &&
                WindowFromPoint(new ScreenPoint(left, bottom)) == window &&
                WindowFromPoint(new ScreenPoint(right, bottom)) == window &&
                WindowFromPoint(new ScreenPoint(left + width / 2, top + height / 2)) == window;
        }

        private static void MouseButton(uint flags) {
            var mouse = new Input[] { new Input { Mouse = new MouseInput { Flags = flags } } };
            if (SendInput(1, mouse, Marshal.SizeOf(typeof(Input))) != 1) throw new Win32Exception();
        }

        public static void DragDrop(IntPtr source, IntPtr target, int x, int y, int dragThreshold) {
            foreach (int key in new int[] { 1, 2, 4, 16, 17, 18 }) {
                if (GetAsyncKeyState(key) < 0) throw new InvalidOperationException("Release pointer buttons and modifiers first.");
            }
            var from = Bounds(source);
            var to = Bounds(target);
            var start = new ScreenPoint(from.Left + x, from.Top + y);
            var end = new ScreenPoint(to.Left + x, to.Top + y);
            if (WindowFromPoint(start) != source || WindowFromPoint(end) != target) {
                throw new InvalidOperationException("Drag test windows must be unobstructed.");
            }
            ScreenPoint previous;
            if (!GetCursorPos(out previous)) throw new Win32Exception();
            bool down = false;
            try {
                if (!SetCursorPos(start.X, start.Y)) throw new Win32Exception();
                Thread.Sleep(100);
                MouseButton(0x0002); // MOUSEEVENTF_LEFTDOWN
                down = true;
                Thread.Sleep(100);
                if (!SetCursorPos(start.X + dragThreshold, start.Y)) throw new Win32Exception();
                Thread.Sleep(180);
                if (!SetCursorPos(end.X, end.Y)) throw new Win32Exception();
                Thread.Sleep(240);
                uint expectedProcess, dropProcess;
                GetWindowThreadProcessId(target, out expectedProcess);
                GetWindowThreadProcessId(WindowFromPoint(end), out dropProcess);
                ScreenPoint current;
                if (!GetCursorPos(out current) || current.X != end.X || current.Y != end.Y || dropProcess != expectedProcess) {
                    throw new InvalidOperationException("Drag target became unavailable.");
                }
                MouseButton(0x0004); // MOUSEEVENTF_LEFTUP
                down = false;
                Thread.Sleep(120);
            } finally {
                try {
                    if (down) {
                        // Abort over the original isolated folder.
                        SetCursorPos(start.X, start.Y);
                        MouseButton(0x0004);
                    }
                } finally {
                    SetCursorPos(previous.X, previous.Y);
                }
            }
        }

        public static void Expose(IntPtr window) {
            // TOPMOST + NOSIZE | NOMOVE | NOACTIVATE | ASYNCWINDOWPOS.
            if (!SetWindowPos(window, new IntPtr(-1), 0, 0, 0, 0, 0x4013)) throw new Win32Exception();
        }

        public static IntPtr CreateBackdrop(Rect rect) {
            // A topmost, nonactivating STATIC (SS_BLACKRECT), owned by the
            // benchmark process, keeps the test grid's translucency private.
            var popup = CreateWindowExW(0x08000088, "STATIC", "", 0x80000004,
                rect.Left, rect.Top, rect.Width, rect.Height, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero);
            if (popup == IntPtr.Zero) throw new Win32Exception();
            ShowWindow(popup, 4); // SW_SHOWNOACTIVATE
            UpdateWindow(popup);
            return popup;
        }

        public static void CloseBackdrop(IntPtr window) {
            if (!DestroyWindow(window)) throw new Win32Exception();
        }

        public static void Post(IntPtr window, uint msg, int wParam, int lParam) {
            if (!PostMessageW(window, msg, new IntPtr(wParam), new IntPtr(lParam))) throw new Win32Exception();
        }

        public static uint Message(string name) {
            uint msg = RegisterWindowMessageW(name);
            if (msg == 0) throw new Win32Exception();
            return msg;
        }

        public static int Point(int x, int y) {
            return unchecked((y << 16) | (x & 0xffff));
        }

        public static void Seed(string folder, int count) {
            Directory.CreateDirectory(folder);
            for (int index = 0; index < count; index++) {
                string leaf = String.Format(CultureInfo.InvariantCulture, "Report {0} sample.txt", index);
                using (File.Create(Path.Combine(folder, leaf))) { }
            }
        }

        public static void SeedThumbnails(string folder) {
            const int width = 320, height = 240, stride = width * 3;
            var pixels = new byte[stride * height];
            for (int i = 0; i < 36; i++) {
                for (int y = 0; y < height; y++) {
                    for (int x = 0; x < width; x++) {
                        int offset = y * stride + x * 3;
                        pixels[offset] = (byte)(x + 31 * i);
                        pixels[offset + 1] = (byte)(y + 17 * i);
                        pixels[offset + 2] = (byte)(x / 3 + y / 2 + 13 * i);
                    }
                }
                string leaf = String.Format(CultureInfo.InvariantCulture, "0 Image {0}.bmp", i);
                using (var bmp = new BinaryWriter(File.Create(Path.Combine(folder, leaf)))) {
                    bmp.Write((ushort)0x4d42);
                    bmp.Write(pixels.Length + 54);
                    bmp.Write(0);
                    bmp.Write(54);
                    bmp.Write(40);
                    bmp.Write(width);
                    bmp.Write(height);
                    bmp.Write((ushort)1);
                    bmp.Write((ushort)24);
                    bmp.Write(new byte[24]);
                    bmp.Write(pixels);
                }
            }
        }
    }

    // The observer avoids the 15.6 ms granularity of an ordinary short Sleep.
    public sealed class PollTimer : IDisposable {
        private IntPtr timer;

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern IntPtr CreateWaitableTimerExW(IntPtr attrs, string name, uint flags, uint desiredAccess);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool SetWaitableTimer(IntPtr timer, ref long due, int period, IntPtr routine, IntPtr arg, bool wake);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern uint WaitForSingleObject(IntPtr handle, uint ms);
        [DllImport("kernel32.dll")]
        private static extern bool CloseHandle(IntPtr handle);

        public PollTimer() {
            timer = CreateWaitableTimerExW(IntPtr.Zero, null, 2, 0x00100002);
            if (timer == IntPtr.Zero) throw new Win32Exception();
        }

        public void Sleep() {
            long due = -20000; // 2 ms relative interval in 100 ns units
            if (!SetWaitableTimer(timer, ref due, 0, IntPtr.Zero, IntPtr.Zero, false) || WaitForSingleObject(timer, 1000) != 0) {
                throw new InvalidOperationException("Measurement timer wait failed.");
            }
        }

        public void Dispose() {
            if (timer != IntPtr.Zero) CloseHandle(timer);
            timer = IntPtr.Zero;
        }
    }

    // Capture one small client-area sample through the screen DC. The process under
    // test is never asked to repaint by the observer.
    public sealed class PixelProbe : IDisposable {
        private readonly int width, height;
        private readonly int[] pixels;
        private IntPtr screen, dc, bitmap, previous, bits;

        [StructLayout(LayoutKind.Sequential)]
        private struct BitmapInfo {
            public uint Size;
            public int Width, Height;
            public ushort Planes, Bits;
            public uint Compression, ImageSize;
            public int XpelsPerMeter, YpelsPerMeter;
            public uint ColorsUsed, ColorsImportant;
        }

        [DllImport("user32.dll")]
        private static extern IntPtr GetDC(IntPtr window);
        [DllImport("user32.dll")]
        private static extern int ReleaseDC(IntPtr window, IntPtr dc);
        [DllImport("gdi32.dll")]
        private static extern IntPtr CreateCompatibleDC(IntPtr dc);
        [DllImport("gdi32.dll")]
        private static extern bool DeleteDC(IntPtr dc);
        [DllImport("gdi32.dll")]
        private static extern bool DeleteObject(IntPtr obj);
        [DllImport("gdi32.dll")]
        private static extern IntPtr SelectObject(IntPtr dc, IntPtr obj);
        [DllImport("gdi32.dll")]
        private static extern IntPtr CreateDIBSection(IntPtr dc, ref BitmapInfo info, uint usage, out IntPtr bits, IntPtr mapping, uint offset);
        [DllImport("gdi32.dll", SetLastError = true)]
        private static extern bool BitBlt(IntPtr dest, int dx, int dy, int w, int h, IntPtr src, int sx, int sy, uint rop);
        [DllImport("gdi32.dll")]
        private static extern bool GdiFlush();

        public PixelProbe(int width, int height) {
            this.width = width;
            this.height = height;
            pixels = new int[width * height];
            try {
                screen = GetDC(IntPtr.Zero);
                if (screen == IntPtr.Zero) throw new InvalidOperationException("No interactive screen DC.");
                dc = CreateCompatibleDC(screen);
                if (dc == IntPtr.Zero) throw new InvalidOperationException("Cannot create probe DC.");
                var info = new BitmapInfo { Size = 40, Width = width, Height = -height, Planes = 1, Bits = 32 };
                bitmap = CreateDIBSection(dc, ref info, 0, out bits, IntPtr.Zero, 0);
                if (bitmap == IntPtr.Zero) throw new InvalidOperationException("Cannot create probe DIB.");
                previous = SelectObject(dc, bitmap);
                if (previous == IntPtr.Zero) throw new InvalidOperationException("Cannot select probe DIB.");
            } catch {
                Dispose();
                throw;
            }
        }

        private void Capture(int x, int y) {
            if (!BitBlt(dc, 0, 0, width, height, screen, x, y, 0x00cc0020)) throw new Win32Exception();
            GdiFlush();
            Marshal.Copy(bits, pixels, 0, pixels.Length);
        }

        public bool HasBrightContent(int x, int y) {
            Capture(x, y);
            int bright = 0;
            foreach (int pixel in pixels) {
                if ((pixel & 0xff) >= 130 && ((pixel >> 8) & 0xff) >= 130 && ((pixel >> 16) & 0xff) >= 130) bright++;
            }
            return bright > pixels.Length / 100;
        }

        public bool IsBlack(int x, int y) {
            Capture(x, y);
            foreach (int pixel in pixels) if ((pixel & 0xffffff) != 0) return false;
            return true;
        }

        public ulong Hash(int x, int y) {
            Capture(x, y);
            ulong hash = 14695981039346656037UL;
            foreach (int pixel in pixels) hash = unchecked((hash ^ (uint)(pixel & 0xffffff)) * 1099511628211UL);
            return hash;
        }

        // Saves the last captured region. The caller positions it entirely
        // inside an isolated test grid before capturing.
        public void WriteBitmap(string path) {
            using (var bmp = new BinaryWriter(File.Create(path))) {
                bmp.Write((ushort)0x4d42);
                bmp.Write(pixels.Length * 4 + 54);
                bmp.Write(0);
                bmp.Write(54);
                bmp.Write(40);
                bmp.Write(width);
                bmp.Write(-height);
                bmp.Write((ushort)1);
                bmp.Write((ushort)32);
                bmp.Write(new byte[24]);
                foreach (int pixel in pixels) bmp.Write(pixel | unchecked((int)0xff000000));
            }
        }

        public void Dispose() {
            if (previous != IntPtr.Zero) SelectObject(dc, previous);
            if (bitmap != IntPtr.Zero) DeleteObject(bitmap);
            if (dc != IntPtr.Zero) DeleteDC(dc);
            if (screen != IntPtr.Zero) ReleaseDC(IntPtr.Zero, screen);
            previous = bitmap = dc = screen = IntPtr.Zero;
        }
    }
}
