//! An op's failure, by its class (`ordo_fault::Faulty`): the pool's when a
//! pool error is underneath it, broken otherwise.

impl ordo_fault::Faulty for crate::ExecFail {
    fn fault_class(&self) -> ordo_fault::FaultClass {
        self.pool_error()
            .map_or(ordo_fault::FaultClass::Broken, crate::PoolError::class)
    }
}
