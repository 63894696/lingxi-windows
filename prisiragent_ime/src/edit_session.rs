//! ITfEditSession 实现 — TSF 规定的 document 修改唯一合法通道(T25+ 架构修复)。
//!
//! **为什么需要这个模块(2026-09-01 真根因)**:
//! TSF 架构硬性要求:凡是读写 document 内容 / selection 的操作
//! (`ITfRange::SetText`、`ITfContextComposition::StartComposition`、
//! `ITfInsertAtSelection::InsertTextAtSelection`、`ITfComposition::EndComposition`、
//! 甚至 `ITfContext::GetStart`)都**必须**在 `ITfEditSession::DoEditSession(ec)` 回调里执行,
//! 由 `ITfContext::RequestEditSession(tid, session, TF_ES_SYNC|TF_ES_READWRITE)` 触发。
//! 直接在 OnKeyDown 同步上下文里调 → ec(edit cookie)无效 → GetStart/SetText 返错
//! (实测 `GetStart ok=false`)→ composition 建不起来 → 按键被吃但字不上屏。
//!
//! **设计**:
//!   - `DocOp` 枚举:一次 edit session 要干的 document 操作。
//!     display/commit 文本在 OnKeyDown 主线程(读 pinyin 状态机)算好塞进来,
//!     edit session 只负责"怎么写 document",不管拼音逻辑 — 职责单一,不易崩。
//!   - `PrisirEditSession` 实现 `ITfEditSession`,持有若干 `Arc<Mutex<>>` 字段的克隆
//!     (composition / composition_range / context),不持有整个 COM 对象 → 无循环引用。
//!   - `run_edit_session(...)` 是给 OnKeyDown 调的一站式入口:构造 session + RequestEditSession。

use std::sync::{Arc, Mutex};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::UI::TextServices::*;

/// 一次 edit session 要执行的 document 操作。
#[derive(Clone)]
pub(crate) enum DocOp {
    /// 确保 composition 存在(没有就 StartComposition),并把 display 写到 composition range。
    /// 用于:字母键累积拼音、退格改 buffer 后刷新 composing 显示。
    /// display 只放纯拼音 buffer(候选走独立悬浮窗,不写进文档)。
    UpdateComposition { display: String },
    /// 上屏:在当前 selection 插入 text,并 EndComposition + 清 composition 句柄。
    /// 用于:空格/数字选中候选后提交。
    Commit { text: String },
    /// 仅结束 composition(不上屏)。用于:buffer 删空时收尾(composition 已是空文本)。
    /// 不修就上屏卡死(2026-09-01 实测:Esc 后 composition 挂着,后续按键无法再起 composition)。
    EndComposition,
    /// Esc 取消 composition — 丢弃 composition 文本,不留进文档。
    /// 与 EndComposition 的区别:先清空 range 再 End,避免拼音被 finalize 进文档。
    CancelComposition,
}

/// edit session 需要的共享字段(全部 Arc 克隆,来自 TsfInputProcessor)。
/// 独立打包是为了不持有整个 COM 对象,避免 AddRef 循环。
#[derive(Clone)]
pub(crate) struct EditSessionState {
    pub context: Arc<Mutex<Option<ITfContext>>>,
    pub composition: Arc<Mutex<Option<ITfComposition>>>,
    pub composition_range: Arc<Mutex<Option<ITfRange>>>,
}

/// ITfEditSession COM 对象 — RequestEditSession 的回调。
/// `windows::core::implement!` 生成 vtable + AddRef/Release/QI。
#[windows::core::implement(ITfEditSession)]
pub(crate) struct PrisirEditSession {
    op: DocOp,
    st: EditSessionState,
}

impl ITfEditSession_Impl for PrisirEditSession_Impl {
    /// TSF 在拿到 document 写锁后回调这里,ec 是本次合法的 edit cookie。
    /// 所有 GetStart/StartComposition/SetText/InsertText/EndComposition 都必须用 ec。
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        // 归因标记:这次 session 是我们自己的(ITfTextEditSink::OnEndEdit 据此区分内外)。
        mark_self_edit();
        match &self.op {
            DocOp::UpdateComposition { display } => self.update_composition(ec, display),
            DocOp::Commit { text } => self.commit(ec, text),
            DocOp::EndComposition => self.end_composition(ec),
            DocOp::CancelComposition => self.cancel_composition(ec),
        }
    }
}

impl PrisirEditSession_Impl {
    /// 确保 composition 存在 + 把 display 写进 range(composing 下划线显示)。
    fn update_composition(&self, ec: u32, display: &str) -> Result<()> {
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry(&format!("EditSession: UpdateComposition display='{}'", display));
        // 记下这次写的文本,供 OnEndEdit 归因(判断某个 edit record 是不是我们造成的)。
        note_last_write(display);

        // 取 context(供后面 SetSelection 把光标设到拼音串末尾)。
        let ctx_for_sel = {
            let g = self.this.st.context.lock().unwrap_or_else(|e| e.into_inner());
            g.clone()
        };

        // 1. composition 不存在 → StartComposition
        if self.this.st.composition.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            let ctx = {
                let g = self.this.st.context.lock().unwrap_or_else(|e| e.into_inner());
                g.clone()
            };
            let Some(ctx) = ctx else {
                #[cfg(feature = "dllentry_log")]
                crate::com_class_factory::log_dll_entry("EditSession: no context, skip StartComposition");
                return Ok(());
            };
            // 修「按 s 光标跳回你好前面」(2026-09-03 真根因):旧代码用 ctx.GetStart() 拿**文档
            // 起点**建 composition → 每次新 composition 都落在文档开头(「你好」前面),新拼音
            // 插到已上屏文字之前。必须用**当前 selection(光标)**位置建 composition。
            // GetSelection(TF_DEFAULT_SELECTION) 拿光标 range → 折叠到末尾(光标处)→ 在此建 composition。
            let range = {
                let mut fetched: u32 = 0;
                let mut selbuf: [TF_SELECTION; 1] = [TF_SELECTION::default()];
                let got = unsafe { ctx.GetSelection(ec, TF_DEFAULT_SELECTION, &mut selbuf, &mut fetched) };
                if got.is_ok() && fetched > 0 {
                    // 取 selection 的 range(ManuallyDrop 包裹,克隆出独立 range),折叠到末尾 = 光标插入点。
                    let r: Option<ITfRange> = unsafe { core::mem::ManuallyDrop::take(&mut selbuf[0].range) };
                    if let Some(r) = r {
                        let _ = unsafe { r.Collapse(ec, TF_ANCHOR_END) };
                        r
                    } else {
                        // 拿不到 selection range → 退回文档起点(保底,不该发生)。
                        unsafe { ctx.GetStart(ec)? }
                    }
                } else {
                    // GetSelection 失败 → 退回文档起点(保底)。
                    unsafe { ctx.GetStart(ec)? }
                }
            };
            let ctx_comp: ITfContextComposition = ctx.cast()?;
            // composition 终止 sink：只持有共享状态句柄（不持有 COM 对象），不会形成 AddRef 循环。
            // 旧代码用 no-op sink，宿主主动终止 composition 后本地句柄永远留着，
            // heal_stale_composition 只能每键重试且常常拿错上下文 → 退格/标点卡死。
            let sink: ITfCompositionSink = CompositionStateSink { st: self.this.st.clone() }.into();
            let comp = unsafe { ctx_comp.StartComposition(ec, &range, &sink) }?;
            *self.this.st.composition.lock().unwrap_or_else(|e| e.into_inner()) = Some(comp);
            *self.this.st.composition_range.lock().unwrap_or_else(|e| e.into_inner()) = Some(range);
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry("EditSession: StartComposition(at selection) OK");
        }

        // 2. 把 display 写进 composition range。
        //    2026-09-03 真根因(字母累积 + 光标卡最前 + ShiftStart=0 移不动):
        //    之前缓存 StartComposition 时的 range 反复复用,但 SetText 会把它塌成末尾空 range,
        //    下次 SetText 变纯插入 → 拼音叠加;缓存 range 的锚点又被 composition 锁定,ShiftStart
        //    拉不回(实测 moved=0)。正确做法(对齐 rime/weasel):**每次从 composition.GetRange()
        //    现拿当前真实覆盖的活 range**,它始终指着 composition 实际区间,SetText 是真替换,
        //    光标随 composition 末尾走。不再复用缓存 range。
        let comp = {
            let g = self.this.st.composition.lock().unwrap_or_else(|e| e.into_inner());
            g.clone()
        };
        if let Some(comp) = comp {
            match unsafe { comp.GetRange() } {
                Ok(range) => {
                    let wide: Vec<u16> = display.encode_utf16().collect();
                    unsafe { range.SetText(ec, 0, &wide) }?;
                    #[cfg(feature = "dllentry_log")]
                    crate::com_class_factory::log_dll_entry("EditSession: SetText(GetRange) OK");

                    // 修「光标钉在拼音最前」(2026-09-03):composition 内容对了,但 selection 光标
                    // 一直没主动设,宿主默认把它放在 composition 起点 → 字母在光标后方长。
                    // 显式把 selection 设为 composition range 末尾(clone → Collapse(END) → SetSelection,
                    // ase=TF_AE_END 表示活动端在末尾),光标即跟到拼音串尾。
                    if let Some(ctx) = &ctx_for_sel {
                        if let Ok(sel_range) = unsafe { range.Clone() } {
                            let _ = unsafe { sel_range.Collapse(ec, TF_ANCHOR_END) };
                            let mut sel = TF_SELECTION {
                                range: core::mem::ManuallyDrop::new(Some(sel_range)),
                                style: TF_SELECTIONSTYLE { ase: TF_AE_END, fInterimChar: BOOL(0) },
                            };
                            let r = unsafe { ctx.SetSelection(ec, std::slice::from_ref(&sel)) };
                            // SetSelection 不接管 range 所有权；ManuallyDrop 只是满足 FFI 布局，
                            // 调用完必须显式释放，否则每敲一个字母就漏一个 ITfRange 引用。
                            drop(unsafe { core::mem::ManuallyDrop::take(&mut sel.range) });
                            #[cfg(feature = "dllentry_log")]
                            crate::com_class_factory::log_dll_entry(&format!("EditSession: SetSelection(end) ok={}", r.is_ok()));
                        }
                    }
                }
                Err(e) => {
                    #[cfg(feature = "dllentry_log")]
                    crate::com_class_factory::log_dll_entry(&format!("EditSession: GetRange FAIL {e}"));
                }
            }
        }
        Ok(())
    }

    /// 上屏:把结果写进 composition range(替换拼音)→ EndComposition finalize 结果 → 清句柄。
    /// 2026-09-03 修「Explorer 搜索 你好nihao 叠加」:旧流程是 EndComposition(把拼音 finalize
    /// 留在文档) + InsertTextAtSelection(再插结果) → 宿主把拼音残留 + 结果叠加成「你好nihao」。
    /// 正确做法:composition range 还指着拼音时,直接 SetText 替换成结果串,再 EndComposition
    /// finalize —— 文档里只有结果,无拼音残留。range 不存在(极少)才退回 InsertTextAtSelection。
    fn commit(&self, ec: u32, text: &str) -> Result<()> {
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry(&format!("EditSession: Commit text='{}'", text));
        // 归因用:这次写进 document 的就是 text。
        note_last_write(text);

        let ctx = {
            let g = self.this.st.context.lock().unwrap_or_else(|e| e.into_inner());
            g.clone()
        };
        let Some(ctx) = ctx else {
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry("EditSession: no context, commit failed");
            // 以前静默返回 Ok(())，调用方以为字已经上屏、缓冲却被清掉 → 用户丢字。
            return Err(Error::from(E_UNEXPECTED));
        };

        let wide: Vec<u16> = text.encode_utf16().collect();

        // 优先:composition 的活 range 上直接写结果串(替换拼音),再 EndComposition finalize。
        let comp = {
            let mut g = self.this.st.composition.lock().unwrap_or_else(|e| e.into_inner());
            g.take()
        };
        // 缓存的 composition_range 一并清掉(update 已改用 GetRange,不再维护它)。
        self.this.st.composition_range.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(comp) = comp {
            // 用 composition.GetRange() 现拿当前真实覆盖的活 range(同 update_composition 的修法),
            // SetText 真替换拼音为结果串;EndComposition finalize 时光标随 composition 末尾走,
            // 落在结果串之后(修「世界你好」倒置 + 缓存 range 塌掉导致 ShiftStart=0 移不动)。
            match unsafe { comp.GetRange() } {
                Ok(range) => {
                    if let Err(e) = unsafe { range.SetText(ec, 0, &wide) } {
                        #[cfg(feature = "dllentry_log")]
                        crate::com_class_factory::log_dll_entry(&format!("EditSession: Commit SetText FAIL {e}"));
                    }
                    // EndComposition 前把 selection 设到结果串末尾,finalize 后光标落在结果串后,
                    // 下次输入接在后面(修「世界你好」倒置)。
                    if let Ok(sel_range) = unsafe { range.Clone() } {
                        let _ = unsafe { sel_range.Collapse(ec, TF_ANCHOR_END) };
                        let mut sel = TF_SELECTION {
                            range: core::mem::ManuallyDrop::new(Some(sel_range)),
                            style: TF_SELECTIONSTYLE { ase: TF_AE_END, fInterimChar: BOOL(0) },
                        };
                        let r = unsafe { ctx.SetSelection(ec, std::slice::from_ref(&sel)) };
                        drop(unsafe { core::mem::ManuallyDrop::take(&mut sel.range) });
                        #[cfg(feature = "dllentry_log")]
                        crate::com_class_factory::log_dll_entry(&format!("EditSession: Commit SetSelection(end) ok={}", r.is_ok()));
                    }
                }
                Err(e) => {
                    #[cfg(feature = "dllentry_log")]
                    crate::com_class_factory::log_dll_entry(&format!("EditSession: Commit GetRange FAIL {e}"));
                }
            }
            // 2026-11-25 修「提交英文后退格没反应」:EndComposition 失败不能静默吞。
            // 失败意味着 host 仍认为 composition 活着(它才是决定退格归谁处理的一方),
            // 必须把句柄**放回状态**,让 heal_stale_composition 在下一次按键前重试收尾;
            // 之前的 `let _ =` + 句柄已被 take → 状态与 host 不一致,退格被 host 吞掉。
            match unsafe { comp.EndComposition(ec) } {
                Ok(()) => {
                    #[cfg(feature = "dllentry_log")]
                    crate::com_class_factory::log_dll_entry("EditSession: Commit EndComposition OK");
                }
                Err(e) => {
                    #[cfg(feature = "dllentry_log")]
                    crate::com_class_factory::log_dll_entry(&format!(
                        "EditSession: Commit EndComposition FAIL hr=0x{:08X} (句柄放回,等 heal)",
                        e.code().0 as u32));
                    *self.this.st.composition.lock().unwrap_or_else(|e| e.into_inner()) = Some(comp);
                    return Err(e);
                }
            }
            // R1 光标锚点:上屏后光标落在结果串末尾,记下它的屏幕位置。
            // 下一次起笔比对 —— 用户若点了别处/按方向键挪走,语境即作废。
            capture_caret_anchor(ec, &ctx);
            return Ok(());
        }

        // 兜底:无 composition(英文模式逐字母上屏) → 在 selection 插入。
        // 2026-09-03 修「英文连续输入后字母在前」:InsertTextAtSelection 返回插入串的 range,
        // 但不主动设 selection 时宿主光标停在插入串起点 → 下一个字母插到前一个前面(ab→ba)。
        // 用返回的 range 把光标设到刚插入串末尾。
        let insert_at: ITfInsertAtSelection = ctx.cast()?;
        let inserted = unsafe {
            insert_at.InsertTextAtSelection(ec, INSERT_TEXT_AT_SELECTION_FLAGS(0), &wide)
        }?;
        if let Ok(sel_range) = unsafe { inserted.Clone() } {
            let _ = unsafe { sel_range.Collapse(ec, TF_ANCHOR_END) };
            let mut sel = TF_SELECTION {
                range: core::mem::ManuallyDrop::new(Some(sel_range)),
                style: TF_SELECTIONSTYLE { ase: TF_AE_END, fInterimChar: BOOL(0) },
            };
            let _ = unsafe { ctx.SetSelection(ec, std::slice::from_ref(&sel)) };
            drop(unsafe { core::mem::ManuallyDrop::take(&mut sel.range) });
        }
        // 兜底路径同样记锚点(英文逐字母上屏也走这里)。
        capture_caret_anchor(ec, &ctx);
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry("EditSession: Commit InsertTextAtSelection(fallback) OK");
        Ok(())
    }

    /// 仅结束 composition(buffer 删空收尾)。composition 里已是空文本,直接 End 即可。
    /// 2026-09-01 卡死根因:退格清空 buffer 后 composition 仍挂,后续按键无法恢复。
    fn end_composition(&self, ec: u32) -> Result<()> {
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry("EditSession: EndComposition");
        let comp = {
            let mut g = self.this.st.composition.lock().unwrap_or_else(|e| e.into_inner());
            g.take()
        };
        if let Some(comp) = comp {
            // 同 commit:失败必须把句柄放回,否则状态与 host 不一致 → 后续按键被幽灵 composition 吞。
            match unsafe { comp.EndComposition(ec) } {
                Ok(()) => {
                    self.this.st.composition_range.lock().unwrap_or_else(|e| e.into_inner()).take();
                    #[cfg(feature = "dllentry_log")]
                    crate::com_class_factory::log_dll_entry("EditSession: EndComposition OK");
                }
                Err(e) => {
                    #[cfg(feature = "dllentry_log")]
                    crate::com_class_factory::log_dll_entry(&format!(
                        "EditSession: EndComposition FAIL hr=0x{:08X} (句柄放回,等 heal)",
                        e.code().0 as u32));
                    *self.this.st.composition.lock().unwrap_or_else(|e| e.into_inner()) = Some(comp);
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Esc 取消 composition — **丢弃 composition 文本,不留进文档,且前台立即刷新**。
    /// 2026-09-02 两全修复:
    ///   - 只 SetText 空串 → 前台 z 残留不刷新(notepad 对「组合变空」不重绘);
    ///   - 只 EndComposition → z 被 finalize 上屏(2026-09-01 的 bug 复现);
    ///   正确做法:SetText 清空时传 **TF_ST_CORRECTION** flag(告诉宿主这是「更正/删除」
    ///   而非普通编辑),notepad 据此正确重绘删除区域;清空后再 End,无文本可 finalize。
    fn cancel_composition(&self, ec: u32) -> Result<()> {
        use windows::Win32::UI::TextServices::TF_ST_CORRECTION;
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry("EditSession: CancelComposition (SetText CORRECTION + End)");
        // 1. 清空组合 range 文本(丢弃拼音),TF_ST_CORRECTION 触发宿主重绘删除区
        let range = {
            let mut g = self.this.st.composition_range.lock().unwrap_or_else(|e| e.into_inner());
            g.take()
        };
        if let Some(range) = range {
            let r = unsafe { range.SetText(ec, TF_ST_CORRECTION, &[]) };
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry(&format!(
                "EditSession: CancelComposition SetText(CORRECTION,empty) hr={:?}", r.as_ref().map(|_| ()).map_err(|e| e.code().0 as u32)));
        }
        // 2. 结束组合(range 已空,无文本可 finalize)
        let comp = {
            let mut g = self.this.st.composition.lock().unwrap_or_else(|e| e.into_inner());
            g.take()
        };
        if let Some(comp) = comp {
            let r = unsafe { comp.EndComposition(ec) };
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry(&format!(
                "EditSession: CancelComposition EndComposition hr={:?}", r.as_ref().map(|_| ()).map_err(|e| e.code().0 as u32)));
            // 失败 = host 侧组合还在;放回句柄让 heal_stale_composition 下次重试。
            // 不放回的话状态显示「已结束」而 host 仍卡在组合里 → 退格被吞(2026-11-25)。
            if let Err(e) = r {
                *self.this.st.composition.lock().unwrap_or_else(|e| e.into_inner()) = Some(comp);
                self.repaint_host();
                return Err(e);
            }
        }
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry("EditSession: CancelComposition OK");
        // 3. 2026-09-02 「光标不动就不刷新」根因修复:取消组合后 notepad 宿主不重绘删除区,
        //    靠光标 timer/下个输入事件才刷。主动对 notepad 编辑窗 InvalidateRect 强制立即重绘。
        //    ITfContextView::GetWnd 拿宿主窗口句柄(可能失败,如 UWP/无窗宿主,失败不影响功能)。
        self.repaint_host();
        Ok(())
    }

    /// 主动强制宿主窗口重绘 — 取消组合/清空文本后,notepad 这类宿主不会立刻刷新删除区,
    /// 要等光标 timer 或下一个输入事件(实测:光标停闪,任意动作一发生就"秒删")。
    /// 对 active view 的窗口句柄 InvalidateRect(整窗、擦背景)立即触发重绘,不等光标。
    /// GetWnd 对无窗宿主(UWP/某些控件)会失败,此时静默跳过(不影响正确性,只是不加速刷新)。
    fn repaint_host(&self) {
        use windows::Win32::Graphics::Gdi::InvalidateRect;
        let ctx = { let g = self.this.st.context.lock().unwrap_or_else(|e| e.into_inner()); g.clone() };
        let Some(ctx) = ctx else { return };
        let view: std::result::Result<ITfContextView, _> = unsafe { ctx.GetActiveView() };
        let Ok(view) = view else { return };
        // windows-rs 0.58: GetWnd 是返回 Result<HWND> 的方法(无 out 参数)。
        let hwnd: std::result::Result<HWND, _> = unsafe { view.GetWnd() };
        let Ok(hwnd) = hwnd else { return };
        if !hwnd.0.is_null() {
            // 整窗重绘 + 擦背景:true=擦除背景,删除的 z 区域立即清掉。
            let _ = unsafe { InvalidateRect(hwnd, None, true) };
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry("EditSession: repaint_host InvalidateRect OK");
        }
    }
}

/// composition 被宿主主动终止时的清理 sink。
/// 只持有 EditSessionState（Arc<Mutex<...>> 的克隆），不持有 TsfInputProcessor，
/// 因此不会形成 AddRef 循环；但能在宿主侧先结束 composition 时同步清掉本地句柄。
#[windows::core::implement(ITfCompositionSink)]
pub(crate) struct CompositionStateSink {
    st: EditSessionState,
}

impl ITfCompositionSink_Impl for CompositionStateSink_Impl {
    fn OnCompositionTerminated(
        &self,
        _ecwrite: u32,
        pcomposition: Option<&ITfComposition>,
    ) -> Result<()> {
        let current = {
            let g = self.this.st.composition.lock().unwrap_or_else(|e| e.into_inner());
            g.clone()
        };
        // 只清与之匹配的那个 composition：晚到的旧 composition 回调不能把新句柄清掉。
        match (current.as_ref(), pcomposition) {
            (Some(cur), Some(term)) => {
                if windows::core::Interface::as_raw(cur)
                    != windows::core::Interface::as_raw(term)
                {
                    return Ok(());
                }
            }
            (Some(_), None) | (None, Some(_)) => return Ok(()),
            (None, None) => {}
        }
        self.this.st.composition.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.this.st.composition_range.lock().unwrap_or_else(|e| e.into_inner()).take();
        Ok(())
    }
}

/// 一站式入口:在 ctx 上同步跑一个 edit session 执行 op。
/// OnKeyDown 调这个,而不是直接碰 document。
/// 返回 TSF 的 RequestEditSession HRESULT(Ok=执行成功)。
pub(crate) fn run_edit_session(
    tid: u32,
    ctx: &ITfContext,
    st: EditSessionState,
    op: DocOp,
) -> Result<()> {
    let session: ITfEditSession = PrisirEditSession { op, st }.into();
    // TF_ES_SYNC:同步等 session 跑完再返回(OnKeyDown 需要立刻知道结果)。
    // TF_ES_READWRITE:要改 document,需读写锁。
    // windows-rs 把 out-HRESULT 作为返回值:外层 Result 是 RequestEditSession 本身的调用错误,
    // 返回的 HRESULT 是 DoEditSession 的执行结果。
    let flags = TF_ES_SYNC | TF_ES_READWRITE;
    // 2026-09-02 回删卡顿定位:记录 RequestEditSession 拿写锁的耗时。notepad TSF 栈下
    // 同步 session 可能排队 1-2s,这是回删卡的疑似元凶,先量化。
    let _t = std::time::Instant::now();
    let call = unsafe { ctx.RequestEditSession(tid, &session, flags) };
    #[cfg(feature = "dllentry_log")]
    crate::com_class_factory::log_dll_entry(&format!(
        "EditSession: RequestEditSession(RW) took={:.1}ms", _t.elapsed().as_secs_f64() * 1000.0));
    // 2026-09-02 回删删空失败根因:不再静默吞错。RequestEditSession 调用错(外层 Err)
    // 或 session 执行失败(HRESULT 非 S_OK,session 可能根本没跑,composition 没清)→ 记日志暴露。
    match call {
        Err(e) => {
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry(&format!(
                "EditSession: RequestEditSession CALL FAILED hr=0x{:08X}", e.code().0 as u32));
            return Err(e);
        }
        Ok(session_hr) => {
            if session_hr.is_err() {
                #[cfg(feature = "dllentry_log")]
                crate::com_class_factory::log_dll_entry(&format!(
                    "EditSession: DoEditSession SESSION FAILED hr=0x{:08X}", session_hr.0 as u32));
            }
            session_hr.ok()
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// caret 屏幕坐标查询 — 给候选悬浮窗定位用(2026-09-01 新增)
// ──────────────────────────────────────────────────────────────────────

thread_local! {
    /// (left, top, bottom) — top 是 2026-12-05 加的,供候选窗在屏幕底部时翻到光标上方。
    static CARET_RESULT: std::cell::Cell<Option<(i32, i32, i32)>> = const { std::cell::Cell::new(None) };
}

/// 读 composition range(打字时光标处)的屏幕矩形,用于把候选窗定位到光标附近。
/// 返回 (left, top, bottom):bottom 供正常放下方,top 供底部空间不足时翻到上方。
/// ITfContextView::GetTextExt 必须在 edit session 里调,故走只读 session。
/// 无 composition(没在打字)→ None,调用方退化为鼠标位置。
pub(crate) fn query_caret_screen_pos(
    tid: u32,
    ctx: &ITfContext,
    range: Arc<Mutex<Option<ITfRange>>>,
) -> Option<(i32, i32, i32)> {
    let session: ITfEditSession = CaretQuerySession { ctx: ctx.clone(), range }.into();
    let flags = TF_ES_SYNC | TF_ES_READ;
    // 2026-09-02 回删卡顿定位:光标坐标查询也走同步 session,量化其耗时。
    let _t = std::time::Instant::now();
    let hr = unsafe { ctx.RequestEditSession(tid, &session, flags) }.ok()?;
    #[cfg(feature = "dllentry_log")]
    crate::com_class_factory::log_dll_entry(&format!(
        "EditSession: RequestEditSession(caret RO) took={:.1}ms", _t.elapsed().as_secs_f64() * 1000.0));
    hr.ok().ok()?;
    CARET_RESULT.with(|c| c.get())
}

#[windows::core::implement(ITfEditSession)]
struct CaretQuerySession {
    ctx: ITfContext,
    range: Arc<Mutex<Option<ITfRange>>>,
}

impl ITfEditSession_Impl for CaretQuerySession_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        CARET_RESULT.with(|c| c.set(None));
        let Some(range) = self.this.range.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
            return Ok(()); // 无 composition,不在打字 → None
        };
        // 拿 active view → GetTextExt 求 range 的屏幕包围盒。
        let view: ITfContextView = unsafe { self.this.ctx.GetActiveView() }?;
        let mut rc = RECT::default();
        let mut clipped = BOOL::default();
        unsafe { view.GetTextExt(ec, &range, &mut rc, &mut clipped) }?;
        // 候选窗默认放 range 下缘;top 一并返回,供底部空间不足时翻到光标上方。
        // (屏幕坐标,top-left 原点是屏幕。)
        CARET_RESULT.with(|c| c.set(Some((rc.left, rc.top, rc.bottom))));
        Ok(())
    }
}

// ──────────────────────────────────────────────────────────────────────
// ITfTextEditSink 归因 + R1 光标锚点(2026-12-05)
// ──────────────────────────────────────────────────────────────────────
//
// 这里解决 R1/R2 语境缓冲的「什么时候该作废」问题,两条互补通道:
//
// **1. 外部文本改动通道(ITfTextEditSink::OnEndEdit)** — TSF 对每一次 edit session
//    结束时都回调,包括我们自己的上屏/组合刷新。归因错了后果不对称:
//      - 把自己的上屏判成外部 → 每次上屏后清空语境 → R1 静默失效(严重);
//      - 把外部改动判成自己 → 漏一次作废(轻微)。
//    故归因策略保守,三级判定:
//      a. 刚跑完自己的 RW session(SELF_EDIT_GRACE_MS 内)→ 自己的;
//      b. edit record 里没有文本变化(纯属性变更,如组合下划线)→ 自己的(不影响语境);
//      c. edit record 的文本与我们最近一次写入的内容吻合 → 自己的;
//      其余才判外部。取不到 edit record / 枚举失败一律按「自己的」处理,宁漏不误杀。
//
// **2. 光标移动通道(锚点比对)** — TSF 对纯光标移动(点击/方向键)不产生 edit record,
//    OnEndEdit 收不到任何通知。故上屏时把光标屏幕位置记成锚点,下一次起笔时比对:
//    位置变了 = 用户把光标挪走了 → 作废缓冲。全部用已验证可用的
//    GetSelection + ITfContextView::GetTextExt,不依赖 windows-rs 里那批
//    带 out-param 的 IsEqual*/IsEmpty 布尔方法(其 ABI 与本机 msctf.h 不一致)。

/// 我们最近一次跑「自己发起的」读写 edit session 的时刻。
static SELF_EDIT_AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// 最近一次写进 document 的文本(组合刷新写拼音、上屏写结果串),用于 OnEndEdit 归因。
static LAST_WRITE: Mutex<Option<String>> = Mutex::new(None);

/// 上屏后光标所在屏幕位置(锚点)。None = 没测到 → 下次不做比对(不误判)。
static CARET_ANCHOR: Mutex<Option<(i32, i32)>> = Mutex::new(None);

/// 自己的 edit session 的「宽容窗口」。TF_ES_SYNC 下 OnEndEdit 正常在本调用栈内送达;
/// 留 500ms 是为宿主排队/异步投递兜底。窗口内到的回调一律认作自己的编辑。
const SELF_EDIT_GRACE_MS: u128 = 500;

/// 锚点比对容差(像素)。同一位置两次 GetTextExt 应完全一致,留 2px 吸收取整差异。
const ANCHOR_TOLERANCE: i32 = 2;

/// 光标是否离开了锚点(纯函数,可单测)。
fn anchor_moved(anchor: (i32, i32), caret: (i32, i32)) -> bool {
    (caret.0 - anchor.0).abs() > ANCHOR_TOLERANCE
        || (caret.1 - anchor.1).abs() > ANCHOR_TOLERANCE
}

fn mark_self_edit() {
    *SELF_EDIT_AT.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
}

fn note_last_write(text: &str) {
    *LAST_WRITE.lock().unwrap_or_else(|e| e.into_inner()) = Some(text.to_string());
}

/// 上一次自己发起的 edit session 是否就在刚才(OnEndEdit 归因用,见段首注释)。
pub(crate) fn self_edit_recent() -> bool {
    match *SELF_EDIT_AT.lock().unwrap_or_else(|e| e.into_inner()) {
        Some(t) => t.elapsed().as_millis() < SELF_EDIT_GRACE_MS,
        None => false,
    }
}

/// 这次 OnEndEdit 是不是我们自己造成的。无法判断时返回 true(保守:不误杀 R1)。
pub(crate) fn end_edit_is_ours(record: Option<&ITfEditRecord>, ec: u32) -> bool {
    if self_edit_recent() {
        return true;
    }
    let last = LAST_WRITE.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(record) = record else { return true };
    let Ok(enum_ranges) = (unsafe {
        record.GetTextAndPropertyUpdates(TF_GTP_INCL_TEXT, &[])
    }) else {
        return true;
    };
    let mut ranges: [Option<ITfRange>; 8] = Default::default();
    let mut fetched: u32 = 0;
    let got = unsafe { enum_ranges.Next(&mut ranges, &mut fetched) };
    if got.is_err() || fetched == 0 {
        // 没有文本变化 → 纯属性变更(组合下划线、显示属性),不改变「上一句是什么」。
        return true;
    }
    let Some(expect) = last.filter(|s| !s.is_empty()) else {
        // 没记录过自己写了什么 → 无从比对,按自己的处理(宁可漏作废)。
        return true;
    };
    let mut readable = false;
    for r in ranges.iter().take(fetched as usize).flatten() {
        let mut buf = [0u16; 256];
        let mut n: u32 = 0;
        if unsafe { r.GetText(ec, TF_TF_IGNOREEND, &mut buf, &mut n) }.is_err() || n == 0 {
            continue;
        }
        readable = true;
        let text = String::from_utf16_lossy(&buf[..(n as usize).min(buf.len())]);
        // 宿主可能把变化范围报得比我们写的更宽,故用包含判断而非相等。
        if text.contains(expect.as_str()) {
            return true;
        }
    }
    // 一条文本都读不出来 → 无从判断,按自己的处理(保守:宁可漏作废,不可误杀 R1)。
    !readable
}

/// 上屏成功后,把光标屏幕位置记成锚点。取不到就清空锚点(宁可不判断,不误判)。
fn capture_caret_anchor(ec: u32, ctx: &ITfContext) {
    let mut sel: [TF_SELECTION; 1] = [TF_SELECTION::default()];
    let mut fetched: u32 = 0;
    let got = unsafe { ctx.GetSelection(ec, TF_DEFAULT_SELECTION, &mut sel, &mut fetched) };
    let anchor = if got.is_ok() && fetched > 0 {
        // GetSelection 把 range 写进 out 数组;ManuallyDrop 只是满足 FFI 布局,须显式取走。
        let r: Option<ITfRange> = unsafe { core::mem::ManuallyDrop::take(&mut sel[0].range) };
        r.and_then(|r| {
            let _ = unsafe { r.Collapse(ec, TF_ANCHOR_END) };
            let view = unsafe { ctx.GetActiveView() }.ok()?;
            let mut rc = RECT::default();
            let mut clipped = BOOL::default();
            unsafe { view.GetTextExt(ec, &r, &mut rc, &mut clipped) }.ok()?;
            Some((rc.left, rc.top))
        })
    } else {
        None
    };
    *CARET_ANCHOR.lock().unwrap_or_else(|e| e.into_inner()) = anchor;
    #[cfg(feature = "dllentry_log")]
    crate::com_class_factory::log_dll_entry(&format!("EditSession: caret anchor = {:?}", anchor));
}

thread_local! {
    /// 0 = 没测到 / 1 = 光标仍在锚点 / 2 = 已移走
    static ANCHOR_PROBE: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

/// 起笔前判断光标是否已离开上次上屏位置。true = 移走(语境作废)。
/// 没有锚点、拿不到 selection、session 跑不起来 → 一律 false(不误判)。
pub(crate) fn caret_moved_from_anchor(tid: u32, ctx: &ITfContext) -> bool {
    let Some(anchor) = *CARET_ANCHOR.lock().unwrap_or_else(|e| e.into_inner()) else {
        return false;
    };
    ANCHOR_PROBE.with(|c| c.set(0));
    let session: ITfEditSession = AnchorProbeSession { ctx: ctx.clone(), anchor }.into();
    // 只读 session,同步等结果(起笔时要用它决定本次候选是否复用语境)。
    match unsafe { ctx.RequestEditSession(tid, &session, TF_ES_SYNC | TF_ES_READ) } {
        Ok(hr) if hr.is_ok() => {}
        _ => return false,
    }
    ANCHOR_PROBE.with(|c| c.get()) == 2
}

/// 只读取 selection 的屏幕位置,与锚点比对。不碰 document,不产生 edit record。
#[windows::core::implement(ITfEditSession)]
struct AnchorProbeSession {
    ctx: ITfContext,
    anchor: (i32, i32),
}

impl ITfEditSession_Impl for AnchorProbeSession_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        let mut sel: [TF_SELECTION; 1] = [TF_SELECTION::default()];
        let mut fetched: u32 = 0;
        let got = unsafe { self.this.ctx.GetSelection(ec, TF_DEFAULT_SELECTION, &mut sel, &mut fetched) };
        if got.is_err() || fetched == 0 {
            return Ok(());
        }
        let Some(r) = (unsafe { core::mem::ManuallyDrop::take(&mut sel[0].range) }) else {
            return Ok(());
        };
        let _ = unsafe { r.Collapse(ec, TF_ANCHOR_END) };
        let view: ITfContextView = unsafe { self.this.ctx.GetActiveView() }?;
        let mut rc = RECT::default();
        let mut clipped = BOOL::default();
        unsafe { view.GetTextExt(ec, &r, &mut rc, &mut clipped) }?;
        let a = self.this.anchor;
        let moved = anchor_moved(a, (rc.left, rc.top));
        ANCHOR_PROBE.with(|c| c.set(if moved { 2 } else { 1 }));
        Ok(())
    }
}

#[cfg(test)]
mod anchor_tests {
    use super::anchor_moved;

    #[test]
    fn same_position_not_moved() {
        assert!(!anchor_moved((100, 200), (100, 200)));
    }

    #[test]
    fn within_tolerance_not_moved() {
        // 取整差异 1-2px 不应判成移动(否则每次起笔都误清语境)。
        assert!(!anchor_moved((100, 200), (102, 198)));
    }

    #[test]
    fn horizontal_move_detected() {
        // 同一行内把光标点到别处:top 不变、left 变 → 必须判移动。
        assert!(anchor_moved((100, 200), (300, 200)));
    }

    #[test]
    fn vertical_move_detected() {
        // 换行:left 可能相同,top 变 → 必须判移动。
        assert!(anchor_moved((100, 200), (100, 260)));
    }
}
