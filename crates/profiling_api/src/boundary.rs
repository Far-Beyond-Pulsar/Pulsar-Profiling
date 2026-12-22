//! The table `profiling_impl` fills, and its loading.

pulsar_boundary::load! {
    library: "profiling_impl",
    entry: profiling_impl_api,
    pub struct Api {
        pub root: crate::RootApi,
        pub profiler: crate::profiler::ProfilerApi,
        pub scope: crate::scope::ScopeApi,
        pub scope_fns: crate::scope::ScopeFnsApi,
        pub scope_unsafe: crate::scope::ScopeUnsafeApi,
        pub options: crate::options::OptionsApi,
        pub records: crate::records::RecordsApi,
        pub utilities: crate::utilities::UtilitiesApi,
        #[cfg(not(target_arch = "wasm32"))]
        pub database: crate::database::DatabaseApi,
        pub remote: crate::remote::RemoteApi,
        pub publisher: crate::remote::PublisherApi,
        pub target_info: crate::remote::TargetInfoApi,
        pub target_connection: crate::remote::TargetConnectionApi,
    }
}
