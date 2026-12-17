//! Sunucu başına ajan. İlk dilim: Docker olaylarını sorgulamadan dinler ve konteyner durumunu
//! JSON satırları olarak yazar. Ayrıntı: `docs/mimari.md` §3.1.

pub mod docker;
pub mod state;
