#[macro_export]
macro_rules! read_setting {
    () => {
        ::std::env::var("MY_SETTING")
    };
}
