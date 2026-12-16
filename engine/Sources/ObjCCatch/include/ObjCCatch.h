#import <Foundation/Foundation.h>

NS_ASSUME_NONNULL_BEGIN

/// Runs the block. Returns NO and sets the error when the block raises an Objective-C exception.
/// AVFAudio raises exceptions for conditions that Swift cannot catch, for example a tap format
/// that does not match the hardware.
BOOL TintaCatchException(NS_NOESCAPE void (^block)(void), NSError *_Nullable *_Nullable error);

NS_ASSUME_NONNULL_END
