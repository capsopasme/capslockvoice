# CapsLockVoice

Windows 离线语音输入：**长按 CapsLock 说话，松开上屏**。短按仍然是大小写切换。

- 模型：SenseVoice-Small int8（本地 CPU 推理）+ Silero VAD
- 文字用 `SendInput` 直接打出，**不碰剪贴板**
- 程序自身不联网、不写任何文件
- 只支持 Windows 10/11 x64

## 安装

1. 打开仓库的 Actions 页，进最新一次成功的 `build`，下载 `CapsLockVoice-win-x64`。
2. 解压，保持 `models` 文件夹和 `capslockvoice.exe` 在一起。
3. 双击运行。托盘图标由灰变蓝即可使用。exe 没有签名，SmartScreen 拦截时选“仍要运行”。

开机自启：`Win+R` 输入 `shell:startup`，把 exe 的快捷方式放进去。

## 使用

| 操作 | 结果 |
|---|---|
| 短按 CapsLock（< 0.3 秒） | 切换大小写（松开时生效） |
| 长按 | 录音，松开后识别并打到当前光标处 |
| Shift / Ctrl / Alt / Win + CapsLock | 原样交给系统 |
| 按住期间切到管理员权限窗口、弹出 UAC | 取消这次录音（松开事件收不到，文字也打不进去） |
| 右键托盘图标 | 退出 |

托盘颜色：灰 = 加载中，蓝 = 就绪，红 = 录音中，黄 = 识别中。

- 按下的瞬间就开始录音，不用等图标变红再开口。
- 单次最长 2 分钟，到点自动上屏。超过 10 秒的录音会在停顿处分段识别（SenseVoice 整段太长会漏字）。
- 打字快时 CapsLock 和下一个字母重叠按下，会按“短按”处理，大小写顺序不会乱。

## 注意

- **管理员权限的窗口**里按键收不到、文字打不进去，这是 Windows 的限制。需要的话用“任务计划程序”以最高权限启动本程序。
- 说完再打字：识别结果打到**上屏那一刻**的焦点窗口。
- 单独一两个字的短语、中文里夹的英文术语是 SenseVoice 的弱项。
- 短按时麦克风也会被打开一瞬间（随即丢弃），任务栏的麦克风图标可能闪一下。这是为了长按时不丢第一个字。
- 默认录音设备是蓝牙耳机时，每次按 CapsLock（包括短按）都可能让耳机切到通话模式，声音会断一下，开头也可能丢字。把系统默认录音设备改成内置或有线麦克风即可。

## 资源占用

- 空闲：麦克风关闭，所有线程阻塞，不轮询。
- 内存：模型常驻，约 400 MB。
- 识别耗时：在 2 核 2.3 GHz 的服务器 CPU 上，3 秒语音约 0.15 秒，10 秒约 0.6 秒。

## 从源码构建

需要 Rust（MSVC 工具链）。

```powershell
./scripts/fetch-models.ps1          # 下载并校验模型到 .\models
cargo build --release
Copy-Item -Recurse models target\release\models
target\release\capslockvoice.exe
```

可调的常量：长按阈值 `HOLD_MS`（`src/win/hook.rs`）、松开后多录的尾音 `TAIL`（`src/win/audio.rs`）、识别语言 `LANGUAGE`（`src/asr.rs`，默认 `zh`，可改 `auto`）。

推送 `v*` 标签会自动发布 Release。

## 结构

```
src/gesture.rs     CapsLock 长按/短按状态机（纯逻辑）
src/asr.rs         SenseVoice + VAD、分段、拼接
src/win/hook.rs    键盘钩子线程
src/win/focus.rs   判断钩子是否还看得到键盘（管理员窗口、安全桌面）
src/win/audio.rs   WASAPI 录音（按需打开）
src/win/inject.rs  SendInput 上屏
src/win/ui.rs      托盘图标、锁屏/休眠处理
```

模型版权归其作者所有，见下载包内 `models/SenseVoice-LICENSE.txt`。
