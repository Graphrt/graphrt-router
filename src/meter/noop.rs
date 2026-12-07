use async_trait::async_trait;

use super::{CommitRequest, Meter, MeterError, Reservation, ReserveRequest, Settlement};

/// Meter for a router that runs without billing. It reserves nothing and charges nobody.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopMeter;

#[async_trait]
impl Meter for NoopMeter {
    fn charges(&self) -> bool {
        false
    }

    async fn reserve(&self, req: &ReserveRequest) -> Result<Reservation, MeterError> {
        Ok(Reservation {
            hold_id: None,
            request_id: req.request_id.clone(),
            held_micro: 0,
            available_after_micro: None,
        })
    }

    async fn commit(
        &self,
        _reservation: &Reservation,
        _commit: &CommitRequest,
    ) -> Result<Settlement, MeterError> {
        Ok(Settlement {
            available_micro: None,
        })
    }

    async fn release(&self, _reservation: &Reservation) -> Result<(), MeterError> {
        Ok(())
    }
}
