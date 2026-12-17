// InputController.mm — IMK 输入控制器实现。
// 处理按键 → 维护拼音缓冲 → 引擎查询 → IMKCandidates 候选窗 → 上屏。
#import "InputController.h"

@implementation LingxiInputController

- (instancetype)initWithServer:(IMKServer *)server delegate:(id)delegate client:(id)inputClient {
    self = [super initWithServer:server delegate:delegate client:inputClient];
    if (self) {
        _buffer = [NSMutableString string];
        _words = [NSMutableArray array];
        _bridge = [[LingxiEngineBridge alloc] init];
        [_bridge loadFromBundle];
        _chineseMode = YES;
        _selectedIndex = 0;
        // IMKCandidates 必须由输入法自己创建并持有（IMKInputController 无 -candidates getter）
        _candidatesWindow = [[IMKCandidates alloc]
                             initWithServer:server
                                  panelType:kIMKSingleColumnScrollingCandidatePanel];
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

/// replacementRange 用"未指定"表示在当前光标处操作
- (NSRange)unspecifiedRange { return NSMakeRange(NSNotFound, 0); }

- (NSDictionary *)compositionAttributes {
    return @{ NSUnderlineStyleAttributeName: @(NSUnderlineStyleSingle),
              NSForegroundColorAttributeName: [NSColor labelColor] };
}

/// 用当前缓冲刷新候选窗
- (void)refreshCandidates:(id)sender {
    [_words removeAllObjects];
    if ([_buffer length] > 0 && _chineseMode) {
        std::string json = [_bridge query:[_buffer UTF8String]];
        [_words addObjectsFromArray:[self parseCandidates:json]];
    }
    _selectedIndex = 0;

    if ([_words count] > 0) {
        // IMKCandidates 正确 API: setCandidateData: / selectCandidate: / show
        [_candidatesWindow setCandidateData:_words];
        [_candidatesWindow selectCandidate:0];
        [_candidatesWindow performSelector:@selector(show) withObject:nil afterDelay:0];
        // marked text 显示拼音（属性随 attributed string 传递）
        NSAttributedString *marked = [[NSAttributedString alloc]
                                      initWithString:_buffer
                                          attributes:[self compositionAttributes]];
        [sender setMarkedText:marked
               selectionRange:NSMakeRange([_buffer length], 0)
             replacementRange:[self unspecifiedRange]];
    } else {
        [_candidatesWindow hide];
        [sender setMarkedText:@""
               selectionRange:NSMakeRange(0, 0)
             replacementRange:[self unspecifiedRange]];
    }
}

#pragma mark - 上屏 / 清空

- (void)clearBuffer {
    [_buffer setString:@""];
    [_words removeAllObjects];
    [_candidatesWindow hide];
}

- (void)selectCandidate:(NSInteger)index client:(id)sender {
    if (index < 0 || index >= (NSInteger)[_words count]) return;
    NSString *word = _words[(NSUInteger)index];
    [sender insertText:word replacementRange:[self unspecifiedRange]];
    if ([_buffer length] > 0) {
        [_bridge learn:[_buffer UTF8String] selected:[word UTF8String]];
    }
    [self clearBuffer];
    [sender setMarkedText:@"" selectionRange:NSMakeRange(0, 0) replacementRange:[self unspecifiedRange]];
}

#pragma mark - 事件处理（IMKServerInput 协议）

- (BOOL)handleEvent:(NSEvent *)event client:(id)sender {
    // 非中文模式：原样透传，空格切回中文
    if (!_chineseMode) {
        if ([event keyCode] == 49) { // Space
            _chineseMode = YES;
            NSLog(@"[LingxiIME] mode -> Chinese");
            return YES;
        }
        return NO;
    }

    NSString *chars = [event characters];
    if (!chars || [chars length] == 0) return NO;
    unichar ch = [chars characterAtIndex:0];

    // Esc: 清空缓冲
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
        if (idx < (NSInteger)[_words count]) {
            [self selectCandidate:idx client:sender];
            return YES;
        }
        return NO;
    }

    // 空格：上屏首选
    if (ch == ' ') {
        if ([_words count] > 0) {
            [self selectCandidate:_selectedIndex client:sender];
            return YES;
        }
        return NO;
    }

    // 回车：上屏原始拼音（保留英文输入能力）
    if (ch == 0x0D || ch == 0x03) {
        if ([_buffer length] > 0) {
            [sender insertText:_buffer replacementRange:[self unspecifiedRange]];
            [self clearBuffer];
            [sender setMarkedText:@"" selectionRange:NSMakeRange(0, 0) replacementRange:[self unspecifiedRange]];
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

    // 中英文切换：Shift (keyCode 56/60)
    if ([event keyCode] == 56 || [event keyCode] == 60) {
        if ([_buffer length] == 0) {
            _chineseMode = !_chineseMode;
            NSLog(@"[LingxiIME] mode -> %@", _chineseMode ? @"Chinese" : @"English");
            return YES;
        }
    }

    return NO;
}

#pragma mark - 会话生命周期

- (void)activateServer:(id)sender {
    if (![_bridge ready]) [_bridge loadFromBundle];
}

- (void)deactivateServer:(id)sender {
    [self clearBuffer];
    [sender setMarkedText:@"" selectionRange:NSMakeRange(0, 0) replacementRange:[self unspecifiedRange]];
}

@end
