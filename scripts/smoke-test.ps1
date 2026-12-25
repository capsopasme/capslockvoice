# 在真实 Windows 上跑一遍打包好的程序：能启动、空闲不耗 CPU、键盘钩子行为正确。
param([Parameter(Mandatory)][string]$Exe)
$ErrorActionPreference = 'Stop'

Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class Keys {
    [DllImport("user32.dll")] static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
    [DllImport("user32.dll")] static extern short GetKeyState(int vk);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern IntPtr FindWindowW(string cls, string name);
    [DllImport("user32.dll")] static extern bool PostMessageW(IntPtr hwnd, uint msg, IntPtr w, IntPtr l);
    public static bool Notify(uint msg, int wparam) {
        IntPtr hwnd = FindWindowW("CapsLockVoiceWindow", null);
        return hwnd != IntPtr.Zero && PostMessageW(hwnd, msg, (IntPtr)wparam, IntPtr.Zero);
    }
    public static void CapsLock(int holdMs) {
        keybd_event(0x14, 0x3A, 0, UIntPtr.Zero);
        System.Threading.Thread.Sleep(holdMs);
        keybd_event(0x14, 0x3A, 2, UIntPtr.Zero);
        System.Threading.Thread.Sleep(300);
    }
    public static bool IsOn() { return (GetKeyState(0x14) & 1) != 0; }
}
'@

function Note($text) { Write-Host "::notice title=smoke::$text" }

# 没装钩子时先探一下：这台机器上模拟按键到底生不生效
$before = [Keys]::IsOn()
[Keys]::CapsLock(800)
$inputWorks = [Keys]::IsOn() -ne $before
if ($inputWorks) { [Keys]::CapsLock(50) }

# 放到带中文和空格的目录里跑：底层库处理这类路径是常见的坑
$dir = Join-Path ([IO.Path]::GetTempPath()) '语音 输入测试'
Remove-Item -Recurse -Force $dir -ErrorAction SilentlyContinue
Copy-Item -Recurse (Split-Path -Parent (Resolve-Path $Exe)) $dir
$Exe = Join-Path $dir (Split-Path -Leaf $Exe)

$app = Start-Process $Exe -PassThru
$null = $app.Handle # 先取句柄，退出后才读得到 ExitCode
try {
    Start-Sleep 12
    $app.Refresh()
    if ($app.HasExited) { throw "程序启动后退出了，代码 $($app.ExitCode)" }
    $cpu = $app.TotalProcessorTime.TotalMilliseconds
    Start-Sleep 15
    $app.Refresh()
    $idle = $app.TotalProcessorTime.TotalMilliseconds - $cpu
    # 模型加载失败时进程会停在报错弹窗上，所以要看内存确认模型真的进来了
    if ($app.WorkingSet64 -lt 200MB) { throw '模型没有加载成功' }
    Note ("启动正常；内存 {0:N0} MB；空闲 15 秒占用 CPU {1:N0} ms；线程 {2}" -f ($app.WorkingSet64 / 1MB), $idle, $app.Threads.Count)
    if ($idle -gt 200) { throw "空闲时仍在消耗 CPU：$idle ms / 15s" }

    if ($inputWorks) {
        $start = [Keys]::IsOn()
        [Keys]::CapsLock(1200)
        if ([Keys]::IsOn() -ne $start) { throw '长按不应切换大小写' }
        [Keys]::CapsLock(60)
        if ([Keys]::IsOn() -eq $start) { throw '短按应当切换大小写' }
        [Keys]::CapsLock(60)
        if ([Keys]::IsOn() -ne $start) { throw '第二次短按应当切回' }
        Start-Sleep 2
        $app.Refresh()
        if ($app.HasExited) { throw '长按之后程序退出了' }
        Note '键盘钩子：长按被拦截，短按照常切换大小写'

        # 模拟解锁（WM_WTSSESSION_CHANGE）和唤醒（WM_POWERBROADCAST）：钩子重装后行为不变
        if (-not ([Keys]::Notify(0x2B1, 8) -and [Keys]::Notify(0x218, 0x12))) { throw '找不到程序窗口' }
        Start-Sleep 1
        $start = [Keys]::IsOn()
        [Keys]::CapsLock(1200)
        if ([Keys]::IsOn() -ne $start) { throw '重装钩子后长按切换了大小写' }
        [Keys]::CapsLock(60)
        if ([Keys]::IsOn() -eq $start) { throw '重装钩子后短按没有切换大小写' }
        [Keys]::CapsLock(60)
        Note '解锁/唤醒后重装钩子：行为不变'
    }
    else {
        Note '这台机器不支持模拟按键，跳过钩子测试'
    }

    $second = Start-Process $Exe -PassThru
    if (-not $second.WaitForExit(5000)) { $second.Kill(); throw '重复启动没有自动退出' }

    if ([Keys]::Notify(0x10, 0)) {
        if (-not $app.WaitForExit(10000)) { throw '退出超时' }
        if ($app.ExitCode -ne 0) { throw "退出时崩溃，代码 $($app.ExitCode)" }
        Note '中文路径、单实例、正常退出：通过'

        # 缺模型时要先摘钩子再弹窗：弹窗开着的时候长按也应当照常切换大小写
        Remove-Item -Recurse -Force (Join-Path $dir 'models')
        $broken = Start-Process $Exe -PassThru
        try {
            Start-Sleep 5
            if ($broken.HasExited) { throw '缺模型时应当停在报错弹窗上' }
            if ($inputWorks) {
                $start = [Keys]::IsOn()
                [Keys]::CapsLock(1200)
                if ([Keys]::IsOn() -eq $start) { throw '报错弹窗开着时钩子没有摘掉' }
                [Keys]::CapsLock(50)
                Note '缺模型：报错弹窗开着时键盘钩子已摘除'
            }
        }
        finally {
            if (-not $broken.HasExited) { Stop-Process -Id $broken.Id -Force }
        }
    }
    else {
        Note '找不到程序窗口，跳过退出测试'
    }
}
finally {
    if (-not $app.HasExited) { Stop-Process -Id $app.Id -Force }
}
