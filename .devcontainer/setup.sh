#!/bin/bash
# Setup script for Exo-OS Development Environment
set -e

echo "🚀 Setting up the Exo-OS development environment..."

# Update packages
echo "📦 Installing system dependencies..."
sudo apt-get update
sudo apt-get install -y \
    nasm \
    clang \
    lld \
    llvm \
    qemu-system-x86 \
    xorriso \
    grub-pc-bin \
    mtools

# Configure Rust
echo "🦀 Configuring Rust..."
source "$HOME/.cargo/env"

# Add required Rust components
rustup component add rust-src rustfmt clippy llvm-tools-preview
rustup target add x86_64-unknown-none

# Install bootimage
echo "📀 Installing bootimage..."
cargo install bootimage

# Verify installations
echo ""
echo "✅ Verifying installed tools:"
echo "   Rust: $(rustc --version)"
echo "   Cargo: $(cargo --version)"
echo "   NASM: $(nasm --version)"
echo "   Clang: $(clang --version | head -1)"
echo "   LLD: $(ld.lld --version)"
echo "   QEMU: $(qemu-system-x86_64 --version | head -1)"

echo ""
echo "🎉 Exo-OS environment ready!"
echo ""
echo "Useful commands:"
echo "   make build    - Build the kernel"
echo "   make qemu     - Run with QEMU"
echo "   make help     - Show help"
