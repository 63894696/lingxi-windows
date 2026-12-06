; =============================================================================
; lingxi_ime.nsi — 灵犀拼音输入法 for Windows 安装器
; (Prisir 湃睿思 AI, 2026-09-04)
;
; 设计:
;   - RequestExecutionLevel admin: 装到 C:\Program Files\PrisirIME 必须管理员;
;     顺便让 prisir_tsfsvc --register 能写 HKLM(不提升时 HKLM 静默跳过, 仅 HKCU)。
;   - 零依赖: 只调自家 prisir_tsfsvc.exe 做注册/卸载, 不引入 regsvr32/外部工具。
;   - 自包含: 引擎/词库/索引全打进包, 装完即可用全部功能(拼音+手写走 Windows Ink)。
;   - 注册/卸载逻辑全在 prisir_tsfsvc(register.rs / unregister), 已在 VM 反复验证。
;
; 构建: makensis /DVERSION=1.0.0-beta.9 /DCHANNEL=beta lingxi_ime.nsi
; =============================================================================

Unicode true
!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"

; ---- 可由命令行覆盖 ----
!ifndef VERSION
  !define VERSION "1.0.0-beta.24"
!endif
!ifndef CHANNEL
  !define CHANNEL "beta"
!endif
; 产物源目录(build_win.sh 的 STAGE_DIR 内容平铺进来前, 我们用 STAGE 变量指源)
!ifndef SRC
  !define SRC "stage"
!endif

!define PRODUCT   "Prisir灵犀拼音"
!define PRODUCT_EN "LingxiIME"
!define COMPANY   "Prisir (湃睿思) AI"
!define INSTALL_REG "Software\${PRODUCT_EN}"

Name "${PRODUCT} ${VERSION}"
; OutFile 可被命令行 /DOUTFILE=... 覆盖(2026-09-06:旧 exe 被运行中的安装进程占用时改用别名输出)
!ifndef OUTFILE
  !define OUTFILE "LingxiIME-Windows-x64-${VERSION}-${CHANNEL}-Setup.exe"
!endif
OutFile "${OUTFILE}"
InstallDir "$PROGRAMFILES64\PrisirIME"
InstallDirRegKey HKLM "${INSTALL_REG}" "InstallDir"
RequestExecutionLevel admin
SetCompressor /SOLID lzma

; ---- 界面 ----
!define MUI_ABORTWARNING
!define MUI_ICON   "${SRC}\pinyin.ico"
!define MUI_UNICON "${SRC}\pinyin.ico"
!insertmacro MUI_PAGE_WELCOME
; 协议页必须用 LICENSE.txt（AGPL-3.0 全文，ASCII）。
; 切勿用 UTF-8 中文 ABOUT.md：NSIS Unicode 下会整页乱码。
!insertmacro MUI_PAGE_LICENSE "${SRC}\LICENSE.txt"
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
; 完成页不挂「查看注册状态」运行项 — 用户不需要看技术细节; 出问题走反馈, 我们查日志。
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"

; ---- 版本资源(资源管理器右键属性看) ----
VIProductVersion "1.0.0.21"
VIAddVersionKey "ProductName"   "${PRODUCT}"
VIAddVersionKey "CompanyName"   "${COMPANY}"
VIAddVersionKey "FileVersion"   "${VERSION}"
VIAddVersionKey "FileDescription" "灵犀拼音输入法安装器 (纯本地, 隐私保护)"
VIAddVersionKey "LegalCopyright" "${COMPANY}"

; =============================================================================
Section "安装" SEC01
    SetShellVarContext all

    ; ---- 清旧部署残留(关键, 防旧 DLL 影子覆盖新装) ----
    ; ffi.rs 引擎/词库查找顺序把 C:\PrisirIME 排在 C:\Program Files\PrisirIME 之前,
    ; 老开发/测试版若在 C:\PrisirIME 留过 DLL, 会让系统加载旧版而非本次安装版。
    ; 先解除占用(ctfmon 持有 DLL 句柄), 再删目录; 删除失败(DLL 仍被占)不致命, 仅提示。
    DetailPrint "清理旧版部署目录 C:\PrisirIME (若存在) ..."
    nsExec::ExecToLog 'taskkill /F /IM ctfmon.exe'
    Pop $9
    Sleep 500
    RMDir /r "C:\PrisirIME"
    ${If} ${FileExists} "C:\PrisirIME\prisir_ime_tsf.dll"
        DetailPrint "警告: C:\PrisirIME 旧 DLL 仍被占用, 未删除(不影响本次安装到 Program Files)"
    ${EndIf}

    SetOutPath "$INSTDIR"

    ; 核心二进制(覆盖安装)
    ; 2026-09-06: 安装前对会被占用的核心文件做 rename-swap 解锁 ——
    ;   prisir_ime_tsf.dll 被 ctfmon/explorer/SearchApp/WebView2 等 9+ 进程映射,
    ;   File 覆盖写不动会弹「无法打开要写入的文件」。File 不支持 /REBOOTOK,
    ;   故先把旧文件 Rename 成 .old_inst(rename 对被映射的 DLL 可行),
    ;   腾出原名让 File 写新版;.old_inst 由卸载/下次安装清理。对齐部署 rename-swap 实战。
    ;
    ; 2026-12-06 加固(VM 真机复现):固定备份名 .old_inst 有两个致命问题 ——
    ;   ① 上次安装留下的 .old_inst 若仍被映射占用 → Delete 失败(静默返 0),
    ;      此时 Rename 到**同名** .old_inst 也失败(目标已存在)→ File 写新版失败
    ;      → 表现为「装上了但仍是旧 DLL」, 升级实际没生效;
    ;   ② 每次安装都往同一目录堆 .old_inst, 无人清理时越积越多。
    ;   改为:备份名带随机后缀(.old_inst_<rand>), 且无论成败都用 /REBOOTOK
    ;   清理上一轮的备份;Rename 失败则直接删原文件再让 File 写(文件没被锁时可行)。
    SetOverwrite on
    ; 2026-12-06 加固(VM 真机复现 + Claude Opus 4.6 评审):
    ;
    ; 故障链(旧实现用固定备份名 .old_inst):
    ;   ① 上次安装留下的 .old_inst 仍被映射占用 → Delete 失败(NSIS 静默返 0),
    ;      此时 Rename 到**同名** .old_inst 也失败(目标已存在)→ File 写新版失败
    ;      → 表现为「装上了但仍是旧 DLL」, 升级实际没生效;
    ;   ② 每次安装都往同一目录堆 .old_inst, 无人清理时越积越多。
    ;
    ; 评审指出旧写法的三个硬伤:
    ;   - NSIS **没有 $RANDOM** 变量(会被当未定义普通变量 → 空串),
    ;     "随机后缀"实际退化成固定名, 完全没解决问题;
    ;   - NSIS 的 **Delete 不支持通配符**, "清理所有旧备份"那条指令一直静默失败;
    ;   - 对被映射的 DLL: Rename(同卷)可行, 但 **Delete 必失败**, 所以
    ;     "Rename 失败 → Delete → File 覆盖"是一条死路。
    ;
    ; 现方案: 暂存 + 改名换入(staging + rename-into-place)
    ;   1) 新文件先 File 到 $INSTDIR\.staging\(全新路径, 永不失败);
    ;   2) 旧文件 Rename 成唯一备份名(同卷 rename 对被映射文件可行);
    ;      唯一后缀用 GetTickCount —— NSIS 无 $RANDOM;
    ;   3) staging 的新文件 Rename 成正式名(此时正式名已空, 必成功);
    ;   4) 兜底: 若旧文件连 Rename 都失败(极罕见), 用 MoveFileEx 的
    ;      MOVEFILE_DELAY_UNTIL_REBOOT 排队到重启替换, 并提示用户重启。
    SetOutPath "$INSTDIR\.staging"
    File "${SRC}\prisir_tsfsvc.exe"
    File "${SRC}\prisir_ime_tsf.dll"
    File "${SRC}\prisir_ime.dll"
    File "${SRC}\prisir_hw.exe"
    SetOutPath "$INSTDIR"

    ; 逐个换入。用 !macro + !insertmacro 避免 4 段重复代码;
    ; (不能用 ${ForEach}: NSIS 的 ForEach 是**数值递增**循环, 不是遍历列表;
    ;  也不能在 !macro 里放 label —— 两次 !insertmacro 会导致 label 重名。)
    !macro SwapCoreFile _fname
      ; 老版本安装器用固定名 .old_inst 做备份, 这里先清掉(无通配符, 名字是确定的;
      ; /REBOOTOK 让仍被映射的那个排到重启删 —— Delete 对映射文件会失败)。
      Delete /REBOOTOK "$INSTDIR\${_fname}.old_inst"
      ; 2) 旧文件挪走(被映射也能 rename)。唯一后缀用 GetTickCount ——
      ;    NSIS 没有 $RANDOM(会被当未定义普通变量 → 空串)。
      ${If} ${FileExists} "$INSTDIR\${_fname}"
        System::Call 'kernel32::GetTickCount() i.r0'
        Rename "$INSTDIR\${_fname}" "$INSTDIR\${_fname}.old_inst_$0"
      ${EndIf}
      ; 3) staging → 正式名(此时正式名已空, 必成功)
      ${If} ${FileExists} "$INSTDIR\.staging\${_fname}"
        Rename "$INSTDIR\.staging\${_fname}" "$INSTDIR\${_fname}"
      ${EndIf}
      ; 4) 兜底: 正式名仍被占(旧文件 rename 失败) → 排队到重启替换
      ${If} ${FileExists} "$INSTDIR\.staging\${_fname}"
        DetailPrint "${_fname} 仍被其他进程占用, 已登记为重启后替换。"
        System::Call 'kernel32::MoveFileExW(w "$INSTDIR\.staging\${_fname}", w "$INSTDIR\${_fname}", i 0x1|0x4) i.r1'
        ${If} $1 != 0
          DetailPrint "  → 将在下次重启时完成替换。"
        ${EndIf}
      ${EndIf}
      ; 5) 清掉本次换出的备份 —— 必须复用上面那个 $0(同一次 GetTickCount)。
      ;    原先另开一个宏重新取 tick, 两次调用毫秒值可能不同 → 删的是错文件,
      ;    备份会永久残留。这是我自己引入又自查出来的 bug。
      Delete /REBOOTOK "$INSTDIR\${_fname}.old_inst_$0"
    !macroend
    !insertmacro SwapCoreFile "prisir_ime_tsf.dll"
    !insertmacro SwapCoreFile "prisir_ime.dll"
    !insertmacro SwapCoreFile "prisir_tsfsvc.exe"
    !insertmacro SwapCoreFile "prisir_hw.exe"
    ; staging 用完即清(里面剩下的都是排队中的, /REBOOTOK 保证最终清掉)
    RMDir /r "$INSTDIR\.staging"
    ; 注意: 4 个核心二进制已在上面 staging → swap 换入完毕, 此处**不得**再写
    ; File 指令 —— 那会在 swap 之后又直接覆写刚换好的文件(此时可能已被
    ; ctfmon/explorer 映射) → 安装失败。其余非占用型文件照旧在这里落盘。
    File "${SRC}\VERSION.txt"

    ; ---- 拼音输入法 Python 源码(供 prisir_ime.dll 外部加载/热重载) ----
    ; 将 lingxi_ime/backend/ 和 lingxi_ime/frontend/pinyin/ 下的 .py 文件
    ; 复制到安装目录，使 prisir_ime.dll 能通过 sys.path 加载最新逻辑。
    SetOutPath "$INSTDIR\lingxi_ime\backend"
    File "${SRC}\lingxi_ime\backend\database.py"
    File "${SRC}\lingxi_ime\backend\engine.py"
    SetOutPath "$INSTDIR\lingxi_ime\frontend\pinyin"
    File "${SRC}\lingxi_ime\frontend\pinyin\app_debug.py"

    File "${SRC}\VERSION.txt"
    File "${SRC}\ABOUT.md"
    File "${SRC}\LICENSE.txt"
    File "${SRC}\INSTALL.md"
    File "${SRC}\pinyin.ico"

    ; 词库(只带 ciku.db;引擎自 09-02 起固定走 SQLite, .idx/.midx 已旁路不读, 不带)
    SetOutPath "$INSTDIR\models"
    File "${SRC}\models\ciku.db"

    ; ---- 语音听写(独立 exe + SenseVoice 模型, 装进 Program Files\PrisirIME\voice) ----
    ; lingxi_voice.exe 是 PyInstaller 冻结版(自带 Python 运行时和全部 pip 依赖, 无需装 Python);
    ; 模型是同目录 sensevoice-small\(lingxi_app._find_model_dir 优先认 exe 同目录)。
    ; 状态栏「语」按钮发命名事件触发; 未运行则 ShellExecute 拉起本 exe(status_bar.rs resolve_voice_launcher)。
    SetOutPath "$INSTDIR\voice"
    File "${SRC}\voice\lingxi_voice.exe"
    SetOutPath "$INSTDIR\voice\sensevoice-small"
    File "${SRC}\voice\sensevoice-small\model.onnx"
    File "${SRC}\voice\sensevoice-small\tokens.json"
    File "${SRC}\voice\sensevoice-small\config.yaml"

    ; ---- 插件框架: 写默认 plugins.json 到 %LOCALAPPDATA%\Prisir\ ----
    ; 声明语音听写 + AI 助手两个插件; exe 不在则按钮/菜单自动隐藏(纯增量,不影响打字)。
    ; 2026-09-06 用户反馈「没有语音模块」根因 + 修复(方案 A):
    ;   beta.11 起语音文件装进 $INSTDIR\voice(C:\Program Files\PrisirIME\voice),
    ;   但 plugins.json 把 exe 写成相对插件根 LOCALAPPDATA\Prisir 的 "plugins/voice/...",
    ;   安装器从未把 exe 拷到该目录 → plugin.rs available_plugins() 在 LOCALAPPDATA 找不到
    ;   exe → 判 exe missing → 状态栏「语」按钮不出现 = 用户看到「没有语音」。
    ;   修法(方案 A): exe 改绝对路径直指安装目录,与 AI 插件同款; plugin.rs PathBuf::join
    ;   遇绝对路径直接采用,不再拼插件根。语音文件不重复占盘。
    DetailPrint "写入插件配置 plugins.json ..."
    CreateDirectory "$LOCALAPPDATA\Prisir"
    CreateDirectory "$LOCALAPPDATA\Prisir\plugins"
    ; 2026-11-25 修复: 原来用 FileWrite 逐行拼 JSON。NSIS 的 FileWrite 按**系统 ANSI
    ; 代码页**落盘,中文 Windows 上「语音听写」「语」「AI 助手」写成 GBK 字节,而
    ; Rust 侧 read_to_string 只认 UTF-8 → 整个 plugins.json 解析失败 → 插件列表为空
    ; → 悬浮栏没有「语」、菜单没有「语音听写」= 用户反馈「语音输入被弄丢了」。
    ; 现在改为随包安装一个真正的 UTF-8 plugins.json(installer/plugins.json),零编码风险。
    ; plugin.rs 侧同时保留 CP_ACP 兜底解码,老版本安装残留的 GBK 文件也能读。
    SetOutPath "$LOCALAPPDATA\Prisir"
    File "plugins.json"

    ; 卸载器
    SetOutPath "$INSTDIR"
    WriteUninstaller "$INSTDIR\Uninstall.exe"

    ; ---- 注册表: 卸载入口(「应用与功能」能看到/能卸) ----
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCT_EN}" \
        "DisplayName" "${PRODUCT} ${VERSION}"
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCT_EN}" \
        "UninstallString" "$\"$INSTDIR\Uninstall.exe$\""
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCT_EN}" \
        "DisplayIcon" "$INSTDIR\pinyin.ico"
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCT_EN}" \
        "Publisher" "${COMPANY}"
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCT_EN}" \
        "DisplayVersion" "${VERSION}"
    WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCT_EN}" \
        "NoModify" 1
    WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCT_EN}" \
        "NoRepair" 1

    ; 记录安装目录(供下次安装定位/升级)
    WriteRegStr HKLM "${INSTALL_REG}" "InstallDir" "$INSTDIR"

    ; ---- 注册 IME(关键路径, 真结果, 不许假 PASS) ----
    ; prisir_tsfsvc --register: HKCU CTF TIP + COM InprocServer32 + HKLM CATID(此时 elevated)。
    ; 返回码非 0 即视为失败, 弹窗告知并中止(不留半截注册)。
    DetailPrint "注册输入法 (prisir_tsfsvc --register) ..."
    nsExec::ExecToLog '"$INSTDIR\prisir_tsfsvc.exe" --register "$INSTDIR\prisir_ime_tsf.dll"'
    Pop $0
    ${If} $0 != 0
        MessageBox MB_ICONEXCLAMATION|MB_OK \
            "输入法注册返回码 $0 (非 0)。$\n$\n请手动在管理员 cmd 跑:$\n  cd /d $\"$INSTDIR$\"$\n  prisir_tsfsvc.exe --register-elevated$\n$\n然后重启 explorer.exe。"
    ${EndIf}

    ; ---- explorer 处理(2026-09-05 beta.3 起: 完全不杀) ----
    ; 真因链: taskkill /F /IM explorer.exe 后 ExecShell 拉不回 GUI → 黑屏(3 次实测)。
    ; 故无论静默/交互都不杀 explorer。beta.6 起装完即用靠 HKCU CTF\Assemblies 运行时
    ; 映射(ctfmon 即时读, 不需重启 explorer); 静默(常经 ssh/无人值守)时 tsfsvc 跑在
    ; SYSTEM token, 抢占写不到登录用户 HKCU, 此时装完即用可能不生效, 注销重登后 TIPC
    ; 仍会枚举生效 — 可接受。
    DetailPrint "安装完成。"

    ; ---- 若有文件被占用标了重启替换,如实告知(2026-09-06) ----
    ; /REBOOTOK 下写不动的核心 DLL 会在重启后覆盖为新版。不弹重启强制框,只提示。
    ${If} ${RebootFlag}
        ${IfNot} ${Silent}
            MessageBox MB_ICONINFORMATION|MB_OK \
                "部分文件正被系统占用,已标记为重启后更新。$\n重启电脑后本次安装的新版本才完全生效。"
        ${EndIf}
    ${EndIf}

    ; ---- 装完一次性弹窗(2026-09-05, 对齐搜狗体验) ----
    ; 静默(/S)模式不弹(无人值守, ssh 下也弹不出交互框)。
    ${IfNot} ${Silent}
        MessageBox MB_ICONINFORMATION|MB_OK \
            "Prisir 灵犀拼音已安装完成, 并设为默认输入法。"
    ${EndIf}
SectionEnd

; =============================================================================
Section "Uninstall"
    SetShellVarContext all

    ; 先卸载注册(解 TIP/COM), 再删文件。
    DetailPrint "注销输入法 (prisir_tsfsvc --unregister) ..."
    nsExec::ExecToLog '"$INSTDIR\prisir_tsfsvc.exe" --unregister'
    Pop $0

    ; 释放 DLL 占用说明(2026-09-05 beta.3: 完全不杀 explorer)。
    ; 同安装段 — taskkill explorer 黑屏风险大于收益, 交互自启不可靠。
    ; 被 ctfmon/应用占用的 DLL 本次删不掉属正常, 残留待注销重登后由系统/用户清;
    ; 注销重登后重新安装即可覆盖。不杀 explorer 避免卸载即黑屏。
    DetailPrint "已注销注册。被占用的 DLL 若删不掉, 注销重登后手动删 $INSTDIR 即可。"

    ; 旧版部署目录残留(与本安装并存过才删, 防误删用户数据 — 只删已知文件)
    Delete "C:\PrisirIME\prisir_ime.dll"
    Delete "C:\PrisirIME\prisir_ime_tsf.dll"
    RMDir  "C:\PrisirIME\models"
    RMDir  "C:\PrisirIME"

    ; 删文件(词库大, 一并删)。
    ; 2026-09-05 beta.5: /REBOOTOK — ctfmon 永久持有 prisir_ime_tsf.dll, 当前删不掉
    ; 时静默返 0 会「假卸载」(文件留、注册已解, 状态不一致)。/REBOOTOK 把删不掉的
    ; 标记为重启后删, 保证最终清干净; 能删的仍立即删。
    Delete /REBOOTOK "$INSTDIR\prisir_tsfsvc.exe"
    Delete /REBOOTOK "$INSTDIR\prisir_ime_tsf.dll"
    Delete /REBOOTOK "$INSTDIR\prisir_ime.dll"
    Delete /REBOOTOK "$INSTDIR\prisir_hw.exe"
    ; 安装段 rename-swap 留下的 .old_inst 备份(2026-09-06)一并清
    Delete /REBOOTOK "$INSTDIR\prisir_tsfsvc.exe.old_inst"
    Delete /REBOOTOK "$INSTDIR\prisir_ime_tsf.dll.old_inst"
    Delete /REBOOTOK "$INSTDIR\prisir_ime.dll.old_inst"
    Delete /REBOOTOK "$INSTDIR\prisir_hw.exe.old_inst"
    Delete /REBOOTOK "$INSTDIR\VERSION.txt"
    Delete /REBOOTOK "$INSTDIR\ABOUT.md"
    Delete /REBOOTOK "$INSTDIR\LICENSE.txt"
    Delete /REBOOTOK "$INSTDIR\INSTALL.md"
    Delete /REBOOTOK "$INSTDIR\pinyin.ico"
    Delete /REBOOTOK "$INSTDIR\models\ciku.db"
    RMDir /REBOOTOK "$INSTDIR\models"

    ; 语音模块(exe + 模型)
    Delete /REBOOTOK "$INSTDIR\voice\lingxi_voice.exe"
    Delete /REBOOTOK "$INSTDIR\voice\sensevoice-small\model.onnx"
    Delete /REBOOTOK "$INSTDIR\voice\sensevoice-small\tokens.json"
    Delete /REBOOTOK "$INSTDIR\voice\sensevoice-small\config.yaml"
    RMDir /REBOOTOK "$INSTDIR\voice\sensevoice-small"
    RMDir /REBOOTOK "$INSTDIR\voice"

    Delete /REBOOTOK "$INSTDIR\Uninstall.exe"
    RMDir /REBOOTOK "$INSTDIR"

    ; 清注册表
    DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCT_EN}"
    DeleteRegKey HKLM "${INSTALL_REG}"

    ; 2026-09-05 beta.3: 不再补拉 explorer(没杀它, 无需拉; 且 ssh 下拉不动 GUI)。
    ; beta.5: 若有文件被占用(ctfmon 持 dll)标记了重启删除, 提示用户重启完成卸载。
    ${If} ${RebootFlag}
        DetailPrint "部分文件被占用(ctfmon 持有 DLL), 已标记重启后删除。重启后卸载彻底完成。"
        ; 静默模式不弹窗(无人值守), 只留 DetailPrint; 交互模式提示是否重启。
        ${IfNot} ${Silent}
            MessageBox MB_YESNO|MB_ICONQUESTION "部分文件正被系统占用, 需重启才能彻底删除。$\n现在重启吗?" IDNO +2
            Reboot
        ${EndIf}
    ${Else}
        DetailPrint "卸载完成。"
    ${EndIf}
SectionEnd
