# 灵犀输入法架构设计 — 后端统一、前端独立

## 设计理念
参考翻译插件架构：后端统一处理输入逻辑，前端独立适配不同输入方式（拼音/五笔/语音）。

## 架构图

```
┌─────────────────────────────────────────┐
│           用户交互层（前端）              │
│  ┌─────────┐ ┌─────────┐ ┌─────────┐  │
│  │灵犀·拼音 │ │灵犀·五笔 │ │灵犀·语音 │  │
│  │(键盘输入)│ │(键盘输入)│ │(语音输入)│  │
│  └────┬────┘ └────┬────┘ └────┬────┘  │
└───────┼───────────┼───────────┼───────┘
        │           │           │
        └───────────┴───────────┘
                    │
        ┌───────────▼───────────┐
        │      统一后端核心        │
        │  ┌─────────────────┐  │
        │  │  输入上下文管理    │  │
        │  │  (光标位置/应用类型)│  │
        │  └─────────────────┘  │
        │  ┌─────────────────┐  │
        │  │  候选词引擎       │  │
        │  │  (查询/排序/联想)  │  │
        │  └─────────────────┘  │
        │  ┌─────────────────┐  │
        │  │  词库管理         │  │
        │  │  (SQLite/用户词库) │  │
        │  └─────────────────┘  │
        │  ┌─────────────────┐  │
        │  │  上屏输出         │  │
        │  │  (SendInput/剪贴板)│  │
        │  └─────────────────┘  │
        └───────────────────────┘
```

## 目录结构

```
lingxi_ime/
├── __init__.py
├── backend/                 # 统一后端
│   ├── __init__.py
│   ├── engine.py           # 候选词引擎（查询/排序）
│   ├── context.py          # 输入上下文管理
│   ├── output.py           # 上屏输出（SendInput/剪贴板）
│   └── database.py         # 词库管理（SQLite）
├── frontend/                # 独立前端
│   ├── __init__.py
│   ├── pinyin/             # 灵犀·拼音
│   │   ├── __init__.py
│   │   ├── app.py          # 拼音输入法主程序
│   │   └── ui.py           # 候选词窗口
│   ├── wubi/               # 灵犀·五笔（预留）
│   │   ├── __init__.py
│   │   └── app.py
│   └── voice/              # 灵犀·语音（现有 lingxi_app.py 迁移）
│       ├── __init__.py
│       └── app.py
├── config/                  # 配置
│   ├── __init__.py
│   └── settings.py         # 统一配置管理
└── main.py                  # 入口（选择启动哪个前端）
```

## 核心接口

### 后端接口（Backend API）

```python
class LingXiIMEBackend:
    """统一后端核心"""
    
    def query_candidates(self, input_str: str, ime_type: str = "pinyin") -> list:
        """查询候选词"""
        pass
    
    def get_context(self) -> dict:
        """获取输入上下文（光标位置、应用类型等）"""
        pass
    
    def commit_text(self, text: str, target_hwnd: int = 0):
        """上屏输出"""
        pass
    
    def update_user_dict(self, word: str, pinyin: str):
        """更新用户词库"""
        pass
```

### 前端接口（Frontend Interface）

```python
class LingXiIMEFrotnend:
    """前端基类"""
    
    def __init__(self, backend: LingXiIMEBackend):
        self.backend = backend
    
    def on_input(self, key: str):
        """处理输入"""
        pass
    
    def show_candidates(self, candidates: list):
        """显示候选词"""
        pass
    
    def on_select(self, index: int):
        """选择候选词"""
        pass
```

## 数据流

1. 用户输入（键盘/语音）→ 前端捕获
2. 前端调用 `backend.query_candidates()` 获取候选词
3. 前端显示候选词窗口
4. 用户选择 → 前端调用 `backend.commit_text()` 上屏
5. 后端记录用户选择，更新词频

## 迁移计划

1. **Phase 1**：提取 Yzime 词库 → `backend/database.py`
2. **Phase 2**：实现统一后端 + 灵犀·拼音前端
3. **Phase 3**：迁移灵犀·语音（现有 lingxi_app.py）
4. **Phase 4**：实现灵犀·五笔（预留）
