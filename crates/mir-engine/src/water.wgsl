// A foreshortened water plane. Three travelling waves contribute analytic normal slopes.
// xy are surface slopes; z modulates subsurface light.
fn water_slopes(uv:vec2<f32>,phase:f32)->vec3<f32> {
    let x=uv.x;
    let y=uv.y;
    let z=1./(0.16+y);
    let a=36.*x+7.*z-2.*phase;
    let b=62.*x-12.*z+3.*phase;
    let c=123.*x+25.*z-phase;
    let dx=0.085*cos(a)+0.047*cos(b)+0.026*cos(c);
    let dz=0.105*cos(a)-0.071*cos(b)+0.048*cos(c);
    return vec3<f32>(dx,dz,0.5+0.5*cos(a+b));
}
// The side-view camera is orthographic horizontally. Its virtual water plane
// recedes toward a horizon in camera space, independent of the painted quad.
fn water_eye(screen_y:f32)->vec3<f32>{
    return normalize(vec3<f32>(0.,max(0.01,(screen_y-0.57)/0.20),1.));
}
fn dielectric_reflectance(ci:f32,ct:f32)->f32 {
    let n=1.333;
    let rs=(ci-n*ct)/(ci+n*ct);
    let rp=(n*ci-ct)/(n*ci+ct);
    return (rs*rs+rp*rp)*0.5;
}
