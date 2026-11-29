//! hyper-util's proxy matcher, for Picacho in the browser: the browser
//! chooses proxies itself and tells a page nothing about them, so no
//! request is ever seen to go through one.
pub mod client {
    pub mod proxy {
        pub mod matcher {
            #[derive(Clone, Debug, Default)]
            pub struct Matcher(());
            #[derive(Clone, Debug)]
            pub struct Intercept {
                uri: http::Uri,
            }
            impl Intercept {
                pub fn uri(&self) -> &http::Uri {
                    &self.uri
                }
            }
            #[derive(Debug, Default)]
            pub struct Builder(());
            impl Builder {
                pub fn all(self, _value: impl Into<String>) -> Self {
                    self
                }
                pub fn http(self, _value: impl Into<String>) -> Self {
                    self
                }
                pub fn https(self, _value: impl Into<String>) -> Self {
                    self
                }
                pub fn no(self, _value: impl Into<String>) -> Self {
                    self
                }
                pub fn build(self) -> Matcher {
                    Matcher(())
                }
            }
            impl Matcher {
                pub fn from_system() -> Self {
                    Self(())
                }
                pub fn from_env() -> Self {
                    Self(())
                }
                pub fn builder() -> Builder {
                    Builder(())
                }
                pub fn intercept(&self, _uri: &http::Uri) -> Option<Intercept> {
                    None
                }
            }
        }
    }
}
