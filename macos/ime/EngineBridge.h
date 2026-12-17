// EngineBridge.h — IMK 宿主与 Rust 引擎之间的桥接。
// 负责定位 bundle 内的 libprisir_ime.dylib 和 ciku.db，封装 PrisirEngine。
#pragma once

#import <Foundation/Foundation.h>
#include "prisir_engine.h"

@interface LingxiEngineBridge : NSObject {
    PrisirEngine _engine;
    BOOL _ready;
}

/// 从 bundle Resources 加载引擎与词库。成功返回 YES。
- (BOOL)loadFromBundle;

/// 查询候选，返回 JSON 字符串（引擎原样输出）。
- (std::string)query:(const std::string &)input;

/// 上屏后学习。
- (void)learn:(const std::string &)input selected:(const std::string &)word;

/// 中英文判定: 0=空 1=拼音 2=英文 3=单字母存疑。
- (int)classify:(const std::string &)input;

/// 智能标点: ASCII → 中文标点，无映射返回空串。
- (std::string)punct:(unsigned int)ch reset:(BOOL)reset;

@property (nonatomic, readonly) BOOL ready;
@end
