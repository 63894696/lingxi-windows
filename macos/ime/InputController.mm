// InputController.mm — IMK 输入控制器实现。
// 处理按键 → 维护拼音缓冲 → 引擎查询 → IMKCandidates 候选窗 → 上屏。
#import "InputController.h"

@implementation LingxiInputController

- (instancetype)initWithServer:(IMKServer *)server delegate:(id)delegate client:(id)inputClient {
    self = [super initWithServer:server delegate:delegate client:inputClient];
    if (self) {
        _buffer = [NSMutableString string];
        _candidates = [NSMutableArray array];
        _bridge = [[LingxiEngineBridge alloc] init];
        [_bridge loadFromBundle];
        _chineseMode = YES;
        _selectedIndex = 0;
    }
    return self;
}

#pragma mark - 工具

/// 引擎 JSON 字符串 → NSString 数组（候选词）
- (NSArray<NSString *> *)parseCandidates:(const std::string &)json {
    if (json.empty()) return @[];
    NSString *s = [NSString stringWithUTF8String:json.c_str()];
    NSData *data = [s dataUsingEncoding:NSUTF8StringEncoding];
    id obj = [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
    if (![obj isKindOfClass:[NSArray class]]) return @[];
    NSMutableArray *out = [NSMutableArray array];
    for (id item in (NSArray *)obj) {
        if ([item isKindOfClass:[NSDictionary class]] && item[@"word"]) {
            [out addObject:item[@"word"]];
        }
    }
    return out;
}

/// 用当前缓冲刷新候选窗
- (void)refreshCandidates:(id)sender {
    [_candidates removeAllObjects];
    if ([_buffer length] > 0 && _chineseMode) {
        std::string json = [_bridge query:[_buffer UTF8String]];
        [_candidates addObjectsFromArray:[self parseCandidates:json]];
    }
    _selectedIndex = 0;

    if ([_candidates count] > 0) {
        [[self candidates] setCandidates:_candidates];
        [[self candidates] setSelectedCandidateIndex:0];
        [[self candidates] performSelector:@selector(show) withObject:nil afterDelay:0];
        // 把拼音缓冲作为 visible composition 显示在光标处
        NSDictionary *attrs = [self compositionAttributes];
        [sender setMarkedText:_buffer
               selectionRange:NSMakeRange([_buffer length], 0)
             replacementRange:NSMakeRange(NSNotFound, NSNullLocation)
                   attributes:attrs];
    } else {
        [[self candidates] hide];
        [sender setMarkedText:@"" selectionRange:NSMakeRange(0, 0) replacementRange:NSMakeRange(NSNotFound, NSNullLocation)];
    }
}

- (NSDictionary *)compositionAttributes {
    return @{ NSUnderlineStyleAttributeName: @(NSUnderlineStyleSingle),
              NSForegroundColorAttributeName: [NSColor labelColor] };
}

#pragma mark - 上屏 / 清空

- (void)clearBuffer {
    [_buffer setString:@""];
    [_candidates removeAllObjects];
    [[self candidates] hide];
}

- (void)selectCandidate:(NSInteger)index client:(id)sender {
    if (index < 0 || index >= (NSInteger)[_candidates count]) return;
    NSString *word = _candidates[(NSUInteger)index];
    // 简繁转换（如启用）
    // 上屏并清除 marker
    [sender insertText:word replacementRange:NSMakeRange(NSNotFound, NSNullLocation)];
    if ([_buffer length] > 0) {
        [_bridge learn:[_buffer UTF8String] selected:[word UTF8String]];
    }
    [self clearBuffer];
    [sender setMarkedText:@"" selectionRange:NSMakeRange(0, 0) replacementRange:NSMakeRange(NSNotFound, NSNullLocation)];
}

#pragma mark - 事件处理（IMKServerInput 协议）

- (BOOL)handleEvent:(NSEvent *)event client:(id)sender {
    // 非中文模式：原样透传
    if (!_chineseMode) {
        if ([event keyCode] == 49) { // Space: 切回中文
            _chineseMode = YES;
            [self updateModeMenu];
            return YES;
        }
        return NO;
    }

    NSString *chars = [event characters];
    if (!chars || [chars length] == 0) return NO;
    unichar ch = [chars characterAtIndex:0];

    // Esc (0x1B): 清空缓冲
    if (ch == 0x1B) {
        if ([_buffer length] > 0) { [self clearBuffer]; return YES; }
        return NO;
    }

    // 退格
    if (ch == 0x08 || [event keyCode] == 51) {
        if ([_buffer length] > 0) {
            [_buffer deleteCharactersInRange:NSMakeRange([_buffer length]-1, 1)];
            [self refreshCandidates:sender];
            return YES;
        }
        return NO;
    }

    // 数字选字 1-9
    if (ch >= '1' && ch <= '9') {
        NSInteger idx = ch - '1';
        if (idx < (NSInteger)[_candidates count]) {
            [self selectCandidate:idx client:sender];
            return YES;
        }
        return NO;
    }

    // 空格：上屏首选
    if (ch == ' ') {
        if ([_candidates count] > 0) {
            [self selectCandidate:_selectedIndex client:sender];
            return YES;
        }
        // 无候选：空格原样上屏（英文模式行为）
        return NO;
    }

    // 回车：上屏原始拼音（保留英文输入能力）
    if (ch == 0x0D || ch == 0x03) {
        if ([_buffer length] > 0) {
            [sender insertText:_buffer replacementRange:NSMakeRange(NSNotFound, NSNullLocation)];
            [self clearBuffer];
            [sender setMarkedText:@"" selectionRange:NSMakeRange(0, 0) replacementRange:NSMakeRange(NSNotFound, NSNullLocation)];
            return YES;
        }
        return NO;
    }

    // a-z 字母：加入拼音缓冲
    if ((ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z')) {
        [_buffer appendFormat:@"%c", tolower(ch)];
        [self refreshCandidates:sender];
        return YES;
    }

    // 中英文切换：Shift (方向键码 56/60)
    if ([event keyCode] == 56 || [event keyCode] == 60) {
        if ([_buffer length] == 0) {
            _chineseMode = !_chineseMode;
            [self updateModeMenu];
            return YES;
        }
    }

    return NO;
}

- (void)updateModeMenu {
    // 更新输入源菜单显示（中/英）——后续接状态栏菜单时实现
    NSString *title = _chineseMode ? @"中" : @"英";
    [self setMenu:[self menu]];  // 占位：保持菜单有效
    NSLog(@"[LingxiIME] mode -> %@", title);
}

#pragma mark - 会话生命周期

- (void)activateServer:(id)sender {
    if (![_bridge ready]) [_bridge loadFromBundle];
}

- (void)deactivateServer:(id)sender {
    [self clearBuffer];
    [sender setMarkedText:@"" selectionRange:NSMakeRange(0, 0) replacementRange:NSMakeRange(NSNotFound, NSNullLocation)];
}

@end
