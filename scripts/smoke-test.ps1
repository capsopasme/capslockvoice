# 在真实 Windows 上跑一遍打包好的程序：能启动、空闲不耗 CPU、键盘钩子行为正确。
param([Parameter(Mandatory)][string]$Exe)
$ErrorActionPreference = 'Stop'

Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class Keys {
    [DllImport("user32.dll")] static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
    [DllImport("user32.dll")] static extern short GetKeyState(int vk);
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

$app = Start-Process $Exe -PassThru
try {
    Start-Sleep 12
    $app.Refresh()
    if ($app.HasExited) { throw "程序启动后退出了，代码 $($app.ExitCode)" }
    $cpu = $app.TotalProcessorTime.TotalMilliseconds
    Start-Sleep 15
    $app.Refresh()
    $idle = $app.TotalProcessorTime.TotalMilliseconds - $cpu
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
    }
    else {
        Note '这台机器不支持模拟按键，跳过钩子测试'
    }
}
finally {
    if (-not $app.HasExited) { Stop-Process -Id $app.Id -Force }
}
