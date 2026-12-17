// InputController.h — IMK 输入控制器（核心）。
#import <InputMethodKit/InputMethodKit.h>
#import "EngineBridge.h"

@interface LingxiInputController : IMKInputController {
    NSMutableString *_buffer;           // 当前拼音缓冲
    NSMutableArray<NSString *> *_words; // 候选词列表
    IMKCandidates *_candidatesWindow;   // IMK 候选窗（自己创建持有）
    LingxiEngineBridge *_bridge;
    BOOL _chineseMode;                  // YES=中文拼音, NO=英文原样
    NSInteger _selectedIndex;
}

- (void)selectCandidate:(NSInteger)index client:(id)sender;
- (void)clearBuffer;
@end
