use {
    thiserror::Error,
    crate::function::instance::FunctionInstanceState,
};

pub(crate) struct FunctionMemory {
    memory: wasmtime::Memory,
}

impl FunctionMemory {
    pub(crate) fn new(memory: wasmtime::Memory) -> Self {
        Self { memory }
    }

    pub(crate) fn from_caller(caller: &mut wasmtime::Caller<'_, FunctionInstanceState>) -> Result<Self, FunctionMemoryError> {
        caller.get_export("memory")
            .ok_or(FunctionMemoryError::MemoryNotFound)
            .and_then(|v| v.into_memory().ok_or(FunctionMemoryError::MemoryNotMemory))
            .map(Self::new)
    }

    pub(crate) fn view<'a>(&'a self, context: &'a wasmtime::StoreContext<'_, FunctionInstanceState>) -> FunctionMemoryView<'a> {
        FunctionMemoryView {
            view: self.memory.data(context),
        }
    }

    pub(crate) fn view_mut<'a>(&'a self, context: &'a mut wasmtime::StoreContextMut<'_, FunctionInstanceState>) -> FunctionMemoryViewMut<'a> {
        FunctionMemoryViewMut {
            view: self.memory.data_mut(context),
        }
    }
}

pub(crate) struct FunctionMemoryView<'a> {
    view: &'a [u8],
}

impl<'a> FunctionMemoryView<'a> {
    pub(crate) fn slice(&self, ptr: u64, len: u64) -> Result<&[u8], FunctionMemoryAccessError> {
        let ptr = usize::try_from(ptr).map_err(|_| FunctionMemoryAccessError::OutOfBounds)?;
        let len = usize::try_from(len).map_err(|_| FunctionMemoryAccessError::OutOfBounds)?;
        let end = ptr.checked_add(len).ok_or(FunctionMemoryAccessError::OutOfBounds)?;
        self.view.get(ptr..end).ok_or(FunctionMemoryAccessError::OutOfBounds)
    }

    pub(crate) fn read<T>(&self, addr: u64) -> Result<T, FunctionMemoryAccessError>
    where
        T: zerocopy::FromBytes + zerocopy::KnownLayout + zerocopy::Immutable,
    {
        let addr = usize::try_from(addr).map_err(|_| FunctionMemoryAccessError::OutOfBounds)?;
        let end = addr.checked_add(std::mem::size_of::<T>()).ok_or(FunctionMemoryAccessError::OutOfBounds)?;
        let bytes = self.view.get(addr..end).ok_or(FunctionMemoryAccessError::OutOfBounds)?;
        T::read_from_bytes(bytes).map_err(|_| FunctionMemoryAccessError::OutOfBounds)
    }
}

pub(crate) struct FunctionMemoryViewMut<'a> {
    view: &'a mut [u8],
}

impl<'a> FunctionMemoryViewMut<'a> {
    pub(crate) fn slice_mut(&mut self, ptr: u64, len: u64) -> Result<&mut [u8], FunctionMemoryAccessError> {
        let ptr = usize::try_from(ptr).map_err(|_| FunctionMemoryAccessError::OutOfBounds)?;
        let len = usize::try_from(len).map_err(|_| FunctionMemoryAccessError::OutOfBounds)?;
        let end = ptr.checked_add(len).ok_or(FunctionMemoryAccessError::OutOfBounds)?;
        self.view.get_mut(ptr..end).ok_or(FunctionMemoryAccessError::OutOfBounds)
    }

    pub(crate) fn copy_from_slice(&mut self, ptr: u64, len: u64, copy_from: &[u8]) -> Result<(), FunctionMemoryAccessError> {
        let ptr = usize::try_from(ptr).map_err(|_| FunctionMemoryAccessError::OutOfBounds)?;
        let len = usize::try_from(len).map_err(|_| FunctionMemoryAccessError::OutOfBounds)?;
        let end = ptr.checked_add(len).ok_or(FunctionMemoryAccessError::OutOfBounds)?;
        self.view.get_mut(ptr..end).ok_or(FunctionMemoryAccessError::OutOfBounds)?.copy_from_slice(copy_from);
        Ok(())
    }

    pub(crate) fn write_struct(&mut self, addr: u64, data: impl zerocopy::IntoBytes + zerocopy::Immutable) -> Result<(), FunctionMemoryAccessError> {
        let data = data.as_bytes();
        self.copy_from_slice(addr, data.len() as u64, data)
    }
}

#[derive(Debug, Error)]
pub(crate) enum FunctionMemoryError {
    #[error("memory export not found")]
    MemoryNotFound,

    #[error("exported memory is not a memory")]
    MemoryNotMemory,
}

#[derive(Debug, Error)]
pub(crate) enum FunctionMemoryAccessError {
    #[error("index into function memory is out of bounds of memory view")]
    OutOfBounds,
}
