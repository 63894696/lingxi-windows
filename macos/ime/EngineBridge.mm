// EngineBridge.mm — 定位 bundle 内引擎/词库并初始化 PrisirEngine。
#import "EngineBridge.h"

@implementation LingxiEngineBridge

- (BOOL)loadFromBundle {
    NSBundle *bundle = [NSBundle bundleForClass:[self class]];

    // 引擎 dylib: 优先 bundle 内 Frameworks/，其次 Resources/
    NSString *dylib = [[bundle pathForResource:@"libprisir_ime" ofType:@"dylib" inDirectory:@"Frameworks"] copy];
    if (!dylib) dylib = [[bundle pathForResource:@"libprisir_ime" ofType:@"dylib"] copy];
    if (!dylib) {
        NSLog(@"[LingxiIME] libprisir_ime.dylib not found in bundle");
        return NO;
    }

    // 词库: bundle Resources/models/ciku.db；缺失时退到用户 Application Support
    NSString *db = [[bundle pathForResource:@"ciku" ofType:@"db" inDirectory:@"models"] copy];
    if (!db) {
        NSArray *paths = NSSearchPathForDirectoriesInDomains(NSApplicationSupportDirectory,
                                                             NSUserDomainMask, YES);
        NSString *appSupport = [paths firstObject];
        db = [[appSupport stringByAppendingPathComponent:@"PrisirIME/models/ciku.db"] copy];
    }
    if (!db || ![[NSFileManager defaultManager] fileExistsAtPath:db]) {
        NSLog(@"[LingxiIME] ciku.db not found (bundle=%@)", [[bundle bundlePath] description]);
        return NO;
    }

    _ready = _engine.open([dylib UTF8String], [db UTF8String]);
    if (!_ready) NSLog(@"[LingxiIME] engine.open failed: dylib=%@ db=%@", dylib, db);
    else NSLog(@"[LingxiIME] engine loaded OK: %@", db);
    return _ready;
}

- (std::string)query:(const std::string &)input { return _engine.queryJson(input); }
- (void)learn:(const std::string &)input selected:(const std::string &)word { _engine.learn(input, word); }
- (int)classify:(const std::string &)input { return _engine.classify(input); }
- (std::string)punct:(unsigned int)ch reset:(BOOL)reset { return _engine.punct(ch, reset); }
- (BOOL)ready { return _ready; }

@end
