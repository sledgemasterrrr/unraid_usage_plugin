#[cfg(not(target_os="linux"))] fn main(){} 
#[cfg(target_os="linux")] fn main(){ println!("{:?}", usagelensd::sandbox::lock_down(None)); }
