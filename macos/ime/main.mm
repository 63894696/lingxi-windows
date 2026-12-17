// main.mm — IMK bundle 入口：创建 IMKServer，监听输入会话。
#import <InputMethodKit/InputMethodKit.h>
#import <Cocoa/Cocoa.h>

const NSString *kConnectionName = @"com.prisir.inputmethod.lingxi_Connection";

int main(int argc, char *argv[]) {
    @autoreleasepool {
        // IMK bundle 作为独立进程由 imklaunchagent 拉起。
        // connection name 必须与 Info.plist 的 InputMethodConnectionName 一致。
        IMKServer *server = [[IMKServer alloc]
            initWithName:(NSString *)kConnectionName
         bundleIdentifier:[[NSBundle mainBundle] bundleIdentifier]];
        if (!server) {
            NSLog(@"[LingxiIME] IMKServer init failed");
            return 1;
        }
        // 不常驻的管理坑：进程必须保持运行以服务输入会话，
        // 但安装/注册阶段需退出让 imklaunchagent 接管（见 scripts/install.sh）。
        [[NSApplication sharedApplication] run];
        return 0;
    }
}
