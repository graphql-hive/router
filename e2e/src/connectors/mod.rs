mod budget;
mod context;
mod entities;
mod execution;
mod headers;
mod integration;
mod reload;
mod telemetry;
mod transport;

const CATALOG_ORIGINS: &[&str] = &["https://catalog.example.com"];
const LIBRARY_ORIGINS: &[&str] = &["https://library.example.com", "http://catalog.example.com"];
const NODES_ORIGINS: &[&str] = &["https://nodes.example.com", "http://reading.example.com"];
