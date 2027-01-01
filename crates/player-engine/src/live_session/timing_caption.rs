use crate::contracts::DeliveryKey;
use std::cell::Cell;
thread_local! { static GENERATED: Cell<Option<DeliveryKey>>=const { Cell::new(None) }; }
// publish_captions runs synchronously on this same owner. Nested publications restore
// the previous key, including when a caller unwinds. Default-off never reads the slot.
pub(super) fn generated<R>(key: DeliveryKey, callback: impl FnOnce() -> R) -> R {
    struct Reset(Option<DeliveryKey>);
    impl Drop for Reset {
        fn drop(&mut self) {
            GENERATED.set(self.0);
        }
    }
    let _reset = Reset(GENERATED.replace(Some(key)));
    callback()
}
pub fn is_generated(key: DeliveryKey) -> bool {
    GENERATED.get() == Some(key)
}
